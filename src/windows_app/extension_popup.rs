use std::cell::{Cell, RefCell};
use std::rc::Rc;

use url::Url;
use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Error, PCWSTR, PWSTR, Result};

use super::engine::Environment;
use super::extensions::TemporaryController;
use super::{Command, Event, notify, post_event, ui, wide};

thread_local! {
    static OPEN: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
}

#[derive(Default)]
struct Popup {
    window: Cell<HWND>,
    controller: RefCell<Option<ICoreWebView2Controller>>,
}

pub fn open(
    environment: &Environment,
    owner: HWND,
    anchor: POINT,
    title: &str,
    url: String,
    handoff: Option<TemporaryController>,
) -> Result<()> {
    close(HWND::default());
    let instance = HINSTANCE(unsafe { GetModuleHandleW(None)? }.0);
    let state = Rc::new(Popup::default());
    let hwnd = unsafe {
        CreateDialogParamW(
            Some(instance),
            PCWSTR(206 as *const u16),
            Some(owner),
            Some(window_proc),
            LPARAM(Rc::as_ptr(&state) as isize),
        )?
    };
    state.window.set(hwnd);
    OPEN.with(|open| open.set(hwnd));
    let setup = (|| unsafe {
        ui::dark_titlebar(hwnd);
        SetWindowTextW(hwnd, PCWSTR(wide(title).as_ptr()))?;
        position(hwnd, owner, anchor)?;
        let pending = Rc::clone(&state);
        environment.CreateCoreWebView2Controller(
            hwnd,
            &CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
                move |result, controller| {
                    let _handoff = handoff;
                    if pending.window.get() != hwnd {
                        if let Some(controller) = controller {
                            let _ = controller.Close();
                        }
                        return Ok(());
                    }
                    let result = result.and_then(|()| {
                        let controller = controller.ok_or_else(Error::from_thread)?;
                        pending.controller.replace(Some(controller.clone()));
                        configure(&controller, hwnd, owner, &url)?;
                        let _ = ShowWindow(hwnd, SW_SHOW);
                        controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC)
                    });
                    if let Err(error) = result {
                        let _ = DestroyWindow(hwnd);
                        notify(
                            owner,
                            &format!("Couldn't load the extension popup.\n\n{error}"),
                        );
                    }
                    Ok(())
                },
            )),
        )
    })();
    if setup.is_err() {
        let _ = unsafe { DestroyWindow(hwnd) };
    }
    setup
}

pub fn close(owner: HWND) {
    let hwnd = OPEN.with(Cell::get);
    if !hwnd.0.is_null()
        && (owner.0.is_null() || unsafe { GetWindow(hwnd, GW_OWNER) }.ok() == Some(owner))
    {
        let _ = unsafe { DestroyWindow(hwnd) };
    }
}

fn position(hwnd: HWND, owner: HWND, anchor: POINT) -> Result<()> {
    let mut monitor = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let dpi = GetDpiForWindow(owner).max(96) as i32;
        let found = GetMonitorInfoW(
            MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST),
            &mut monitor,
        );
        if !found.as_bool() {
            return Err(Error::from_thread());
        }
        let work = monitor.rcWork;
        let width = (470 * dpi / 96).min(work.right - work.left);
        let height = (535 * dpi / 96).min(work.bottom - work.top);
        SetWindowPos(
            hwnd,
            None,
            (anchor.x - width).clamp(work.left, work.right - width),
            (anchor.y + 3).clamp(work.top, work.bottom - height),
            width,
            height,
            SWP_NOACTIVATE | SWP_NOZORDER,
        )
    }
}

fn configure(
    controller: &ICoreWebView2Controller,
    hwnd: HWND,
    owner: HWND,
    url: &str,
) -> Result<()> {
    let id = Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned));
    let requested_id = id.clone();
    unsafe {
        let view = controller.CoreWebView2()?;
        let settings = view.Settings()?;
        settings.SetAreHostObjectsAllowed(false)?;
        settings.SetIsWebMessageEnabled(false)?;
        let mut token = 0;
        view.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut uri = PWSTR::null();
                args.Uri(&mut uri)?;
                let uri = take_pwstr(uri);
                let local = Url::parse(&uri).is_ok_and(|url| {
                    url.scheme() == "chrome-extension" && url.host_str() == id.as_deref()
                });
                if !local {
                    args.SetCancel(true)?;
                    open_web_link(owner, uri);
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                args.SetHandled(true)?;
                let mut uri = PWSTR::null();
                args.Uri(&mut uri)?;
                let uri = take_pwstr(uri);
                if requested_id
                    .as_deref()
                    .and_then(|id| super::store_package::page_url(id, &uri))
                    .is_some()
                {
                    post_event(owner, Event::Command(Command::OpenExtensionLink(uri)));
                } else {
                    open_web_link(owner, uri);
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.add_WindowCloseRequested(
            &WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
                PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0))
            })),
            &mut token,
        )?;
        controller.add_AcceleratorKeyPressed(
            &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut key = 0;
                args.VirtualKey(&mut key)?;
                if key == 0x1b {
                    args.SetHandled(true)?;
                    PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0))?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        resize(controller, hwnd)?;
        controller.SetIsVisible(true)?;
        view.Navigate(PCWSTR(wide(url).as_ptr()))
    }
}

fn open_web_link(owner: HWND, url: String) {
    if crate::navigation::web_url(&url).is_some() {
        post_event(owner, Event::Command(Command::OpenExtensionLink(url)));
    }
}

fn resize(controller: &ICoreWebView2Controller, hwnd: HWND) -> Result<()> {
    let mut bounds = RECT::default();
    unsafe {
        GetClientRect(hwnd, &mut bounds)?;
        controller.SetBounds(bounds)
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> isize {
    unsafe {
        if message == WM_INITDIALOG {
            let pointer = lparam.0 as *const Popup;
            Rc::increment_strong_count(pointer);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, lparam.0);
            return 1;
        }
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Popup;
        let Some(state) = pointer.as_ref() else {
            return 0;
        };
        match message {
            WM_SIZE => {
                if let Some(controller) = state.controller.borrow().as_ref() {
                    let _ = resize(controller, hwnd);
                }
            }
            WM_ACTIVATE if wparam.0 as u16 == WA_INACTIVE as u16 => {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                return 1;
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                state.window.set(HWND::default());
                OPEN.with(|open| {
                    if open.get() == hwnd {
                        open.set(HWND::default());
                    }
                });
                if let Some(controller) = state.controller.take() {
                    let _ = controller.Close();
                }
                drop(Rc::from_raw(pointer));
            }
            _ => {}
        }
    }
    0
}
