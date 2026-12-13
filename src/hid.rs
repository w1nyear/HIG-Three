use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::Mutex;
use windows::Win32::Devices::HumanInterfaceDevice::{
    HidP_GetButtonCaps, HidP_GetCaps, HidP_GetUsageValue, HidP_GetUsages, HidP_GetValueCaps,
    HidP_Input, HIDP_BUTTON_CAPS, HIDP_CAPS, HIDP_VALUE_CAPS, PHIDP_PREPARSED_DATA,
};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::UI::Input::{
    GetRawInputData, GetRawInputDeviceInfoW, HRAWINPUT, RAWINPUT, RAWINPUTHEADER, RIDI_PREPARSEDDATA,
    RID_INPUT, RIM_TYPEHID,
};

const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
const HID_USAGE_GENERIC_X: u16 = 0x30;
const HID_USAGE_GENERIC_Y: u16 = 0x31;

const HID_USAGE_PAGE_DIGITIZER: u16 = 0x0D;
const HID_USAGE_DIGITIZER_TIP_SWITCH: u16 = 0x42;
const HID_USAGE_DIGITIZER_CONTACT_ID: u16 = 0x51;
const HID_USAGE_DIGITIZER_CONTACT_COUNT: u16 = 0x54;

static LOGGED_DEVICES: Mutex<Option<HashSet<isize>>> = Mutex::new(None);

#[derive(Debug, Clone, Copy)]
pub struct Contact {
    pub id: u32,
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone)]
pub struct TouchpadReport {
    pub contact_count: u32,
    pub max_contacts_per_packet: usize,
    pub contacts: Vec<Contact>,
    pub x_range: i32,
    pub y_range: i32,
}

/// Parses a `WM_INPUT` `HRAWINPUT` handle from a Precision Touchpad.
pub unsafe fn parse_touchpad_input(lparam: isize) -> Option<TouchpadReport> {
    let hrawinput = HRAWINPUT(lparam as *mut c_void);
    let mut size: u32 = 0;
    let header_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;

    if GetRawInputData(hrawinput, RID_INPUT, None, &mut size, header_size) != 0 || size == 0 {
        return None;
    }

    let mut buffer = vec![0u8; size as usize];
    let read = GetRawInputData(
        hrawinput,
        RID_INPUT,
        Some(buffer.as_mut_ptr() as *mut c_void),
        &mut size,
        header_size,
    );
    if read == u32::MAX {
        crate::log_msg("parse_touchpad_input: GetRawInputData failed");
        return None;
    }

    let raw = &*(buffer.as_ptr() as *const RAWINPUT);
    if raw.header.dwType != RIM_TYPEHID.0 {
        crate::log_msg(&format!("parse_touchpad_input: non-HID dwType={}", raw.header.dwType));
        return None;
    }

    let hid = &raw.data.hid;
    if hid.dwSizeHid == 0 || hid.dwCount == 0 {
        crate::log_msg("parse_touchpad_input: zero hid size/count");
        return None;
    }

    let report_len = (hid.dwSizeHid * hid.dwCount) as usize;
    let mut report_buf = std::slice::from_raw_parts(hid.bRawData.as_ptr(), report_len).to_vec();

    let preparsed_buf = match get_preparsed_data(raw.header.hDevice) {
        Some(b) => b,
        None => {
            crate::log_msg("parse_touchpad_input: get_preparsed_data failed");
            return None;
        }
    };
    let preparsed = PHIDP_PREPARSED_DATA(preparsed_buf.as_ptr() as isize);

    let mut caps = HIDP_CAPS::default();
    let st = HidP_GetCaps(preparsed, &mut caps);
    if st.is_err() {
        crate::log_msg(&format!("parse_touchpad_input: HidP_GetCaps failed: {:?}", st));
        return None;
    }

    let mut value_caps_len = caps.NumberInputValueCaps;
    let mut value_caps = vec![HIDP_VALUE_CAPS::default(); value_caps_len as usize];
    if value_caps_len > 0 {
        let st = HidP_GetValueCaps(
            HidP_Input,
            value_caps.as_mut_ptr(),
            &mut value_caps_len,
            preparsed,
        );
        if st.is_err() {
            crate::log_msg(&format!("parse_touchpad_input: HidP_GetValueCaps failed: {:?}", st));
            return None;
        }
    }

    let mut button_caps_len = caps.NumberInputButtonCaps;
    let mut button_caps = vec![HIDP_BUTTON_CAPS::default(); button_caps_len as usize];
    if button_caps_len > 0 {
        let _ = HidP_GetButtonCaps(
            HidP_Input,
            button_caps.as_mut_ptr(),
            &mut button_caps_len,
            preparsed,
        );
    }

    log_device_caps_once(raw.header.hDevice.0 as isize, &caps, &value_caps, &button_caps);

    let (x_min, x_max) = find_usage_range(&value_caps, HID_USAGE_PAGE_GENERIC, HID_USAGE_GENERIC_X)
        .unwrap_or((0, 1000));
    let (y_min, y_max) = find_usage_range(&value_caps, HID_USAGE_PAGE_GENERIC, HID_USAGE_GENERIC_Y)
        .unwrap_or((0, 1000));

    let mut contact_count: u32 = 0;
    let _ = HidP_GetUsageValue(
        HidP_Input,
        HID_USAGE_PAGE_DIGITIZER,
        0,
        HID_USAGE_DIGITIZER_CONTACT_COUNT,
        &mut contact_count,
        preparsed,
        &report_buf,
    );

    let mut link_collections: Vec<u16> = value_caps
        .iter()
        .filter(|c| {
            c.UsagePage == HID_USAGE_PAGE_GENERIC
                && c.Anonymous.NotRange.Usage == HID_USAGE_GENERIC_X
        })
        .map(|c| c.LinkCollection)
        .collect();
    link_collections.sort_unstable();
    link_collections.dedup();

    let max_contacts_per_packet = link_collections.len();

    let mut contacts = Vec::new();
    for lc in link_collections {
        let mut usages = [0u16; 32];
        let mut usage_len = usages.len() as u32;
        let tip_active = if HidP_GetUsages(
            HidP_Input,
            HID_USAGE_PAGE_DIGITIZER,
            lc,
            usages.as_mut_ptr(),
            &mut usage_len,
            preparsed,
            &mut report_buf,
        )
        .is_ok()
        {
            usages[..usage_len as usize].contains(&HID_USAGE_DIGITIZER_TIP_SWITCH)
        } else {
            true
        };

        if !tip_active {
            continue;
        }

        let mut id: u32 = lc as u32;
        let _ = HidP_GetUsageValue(
            HidP_Input,
            HID_USAGE_PAGE_DIGITIZER,
            lc,
            HID_USAGE_DIGITIZER_CONTACT_ID,
            &mut id,
            preparsed,
            &report_buf,
        );

        let mut raw_x: u32 = 0;
        let mut raw_y: u32 = 0;
        let x_ok = HidP_GetUsageValue(
            HidP_Input,
            HID_USAGE_PAGE_GENERIC,
            lc,
            HID_USAGE_GENERIC_X,
            &mut raw_x,
            preparsed,
            &report_buf,
        )
        .is_ok();
        let y_ok = HidP_GetUsageValue(
            HidP_Input,
            HID_USAGE_PAGE_GENERIC,
            lc,
            HID_USAGE_GENERIC_Y,
            &mut raw_y,
            preparsed,
            &report_buf,
        )
        .is_ok();

        if x_ok && y_ok {
            contacts.push(Contact {
                id,
                x: raw_x as i32,
                y: raw_y as i32,
            });
        }
    }

    Some(TouchpadReport {
        contact_count,
        max_contacts_per_packet,
        contacts,
        x_range: (x_max - x_min).max(1),
        y_range: (y_max - y_min).max(1),
    })
}

fn log_device_caps_once(
    device: isize,
    caps: &HIDP_CAPS,
    value_caps: &[HIDP_VALUE_CAPS],
    button_caps: &[HIDP_BUTTON_CAPS],
) {
    let mut guard = LOGGED_DEVICES.lock().unwrap();
    let set = guard.get_or_insert_with(HashSet::new);
    if !set.insert(device) {
        return;
    }

    let mut summary = format!(
        "HID Device 0x{:X}: UsagePage=0x{:02X}, Usage=0x{:02X}, LinkCollections={}, ValueCaps:",
        device, caps.UsagePage, caps.Usage, caps.NumberLinkCollectionNodes
    );
    for vc in value_caps {
        let usage = unsafe { vc.Anonymous.NotRange.Usage };
        summary.push_str(&format!(
            " [lc={}, page=0x{:02X}, usage=0x{:02X}, min={}, max={}]",
            vc.LinkCollection, vc.UsagePage, usage, vc.LogicalMin, vc.LogicalMax
        ));
    }
    summary.push_str("; ButtonCaps:");
    for bc in button_caps {
        let usage = unsafe { bc.Anonymous.NotRange.Usage };
        summary.push_str(&format!(
            " [lc={}, page=0x{:02X}, usage=0x{:02X}]",
            bc.LinkCollection, bc.UsagePage, usage
        ));
    }
    crate::log_msg(&summary);
}

unsafe fn get_preparsed_data(device: HANDLE) -> Option<Vec<u8>> {
    let mut size: u32 = 0;
    if GetRawInputDeviceInfoW(device, RIDI_PREPARSEDDATA, None, &mut size) != 0 || size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    let res = GetRawInputDeviceInfoW(
        device,
        RIDI_PREPARSEDDATA,
        Some(buf.as_mut_ptr() as *mut c_void),
        &mut size,
    );
    if res == u32::MAX {
        return None;
    }
    Some(buf)
}

fn find_usage_range(caps: &[HIDP_VALUE_CAPS], page: u16, usage: u16) -> Option<(i32, i32)> {
    for cap in caps {
        if cap.UsagePage == page {
            let cap_usage = unsafe { cap.Anonymous.NotRange.Usage };
            if cap_usage == usage {
                return Some((cap.LogicalMin, cap.LogicalMax));
            }
        }
    }
    None
}
