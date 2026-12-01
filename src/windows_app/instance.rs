use std::fs::{self, File, TryLockError};
use std::io;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::time::Duration;

use windows::Win32::Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, Result, w};

use super::{
    FAVICON_MESSAGE, NEW_WINDOW_MESSAGE, collect_site_icons, open_requested_window, request_window,
    wide,
};

const BROKER_CLASS: PCWSTR = w!("StillBrowserLaunchWindow");
const OPEN_WINDOW: usize = 1;
const MAX_ADDRESS_BYTES: usize = 16_384;

pub fn claim(
    directory: PathBuf,
    address: Option<&str>,
) -> io::Result<Option<(PathBuf, File, String)>> {
    let directory = std::path::absolute(directory)?;
    fs::create_dir_all(&directory)?;
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join("profile.lock"))?;
    let mut identity = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(lock.as_raw_handle()), &mut identity) }
        .map_err(io::Error::other)?;
    let channel = format!(
        "Still profile {:08x}-{:08x}{:08x}",
        identity.dwVolumeSerialNumber, identity.nFileIndexHigh, identity.nFileIndexLow
    );
    let title = wide(&channel);

    // A second launch may arrive before the first has published its message window.
    for attempt in 0..25 {
        match lock.try_lock() {
            Ok(()) => return Ok(Some((directory, lock, channel))),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Err(error),
        }
        if let Ok(window) = unsafe {
            FindWindowExW(
                Some(HWND_MESSAGE),
                None,
                BROKER_CLASS,
                PCWSTR(title.as_ptr()),
            )
        } {
            return send_launch(window, address).map(|()| None);
        }
        if attempt < 24 {
            std::thread::sleep(Duration::from_millis(80));
        }
    }
    Err(io::Error::other(
        "This profile is open in an earlier or unresponsive copy of Still. Restart that copy to open more windows.",
    ))
}

fn send_launch(window: HWND, address: Option<&str>) -> io::Result<()> {
    let bytes = address.unwrap_or_default().as_bytes();
    if bytes.len() > MAX_ADDRESS_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "The address is too long.",
        ));
    }
    let data = COPYDATASTRUCT {
        dwData: OPEN_WINDOW,
        cbData: bytes.len() as u32,
        lpData: bytes.as_ptr().cast_mut().cast(),
    };
    let mut accepted = 0;
    let sent = unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(window, Some(&mut pid));
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
        SendMessageTimeoutW(
            window,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM((&data as *const COPYDATASTRUCT) as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
            2500,
            Some(&mut accepted),
        )
    }
    .0 != 0;
    if sent && accepted == 1 {
        Ok(())
    } else {
        Err(io::Error::other(
            "The running Still browser didn't accept the new window request.",
        ))
    }
}

pub fn broker(instance: HINSTANCE, channel: &str) -> Result<HWND> {
    let class = WNDCLASSW {
        hInstance: instance,
        lpszClassName: BROKER_CLASS,
        lpfnWndProc: Some(broker_proc),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&class) } == 0 {
        return Err(windows::core::Error::from_thread());
    }
    let title = wide(channel);
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            BROKER_CLASS,
            PCWSTR(title.as_ptr()),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance),
            None,
        )
    }
}

unsafe extern "system" fn broker_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_COPYDATA if lparam.0 != 0 => {
            let data = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
            if data.dwData != OPEN_WINDOW || data.cbData as usize > MAX_ADDRESS_BYTES {
                return LRESULT(0);
            }
            if data.cbData == 0 {
                request_window(None);
                return LRESULT(1);
            }
            if data.lpData.is_null() {
                return LRESULT(0);
            }
            let bytes = unsafe {
                std::slice::from_raw_parts(data.lpData.cast::<u8>(), data.cbData as usize)
            };
            let Ok(address) = std::str::from_utf8(bytes) else {
                return LRESULT(0);
            };
            request_window(Some(address.to_owned()));
            LRESULT(1)
        }
        NEW_WINDOW_MESSAGE => {
            open_requested_window();
            LRESULT(0)
        }
        FAVICON_MESSAGE => {
            collect_site_icons(hwnd);
            LRESULT(0)
        }
        super::USERSCRIPT_RESPONSE_MESSAGE => {
            super::userscript_network::finish(wparam.0);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}
