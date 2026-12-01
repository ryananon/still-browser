mod appearance;
mod browser;
mod engine;
mod extension_popup;
mod extensions;
mod favicon;
mod instance;
mod profile;
mod shell;
mod store_package;
mod ui;
mod userscript_dependencies;
mod userscript_network;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, GetMonitorInfoW, HDC, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MonitorFromPoint, PAINTSTRUCT,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{InitCommonControls, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_MENU, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, Result, w};

use crate::state::SavedWindow;
use browser::Browser;
use engine::{Download, Environment, PendingController, Popup};
use profile::Profile;
use ui::Ui;

const EVENT_MESSAGE: u32 = WM_APP + 1;
const NEW_WINDOW_MESSAGE: u32 = WM_APP + 2;
const FAVICON_MESSAGE: u32 = WM_APP + 3;
const EXTENSION_DOWNLOAD_MESSAGE: u32 = WM_APP + 4;
const USERSCRIPT_RESPONSE_MESSAGE: u32 = WM_APP + 5;
const SAVE_TIMER: usize = 1;
const RELEASE_TIMER: usize = 2;
const WINDOW_CLASS: PCWSTR = w!("StillBrowserWindow");
type BrowserWindows = HashMap<usize, Rc<RefCell<Browser>>>;

thread_local! {
    static PROFILE: RefCell<Option<Rc<Profile>>> = const { RefCell::new(None) };
    static BROKER: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    static WINDOWS: RefCell<BrowserWindows> = RefCell::default();
    static EVENTS: RefCell<HashMap<usize, VecDeque<Event>>> = RefCell::default();
    static WINDOW_REQUESTS: RefCell<VecDeque<Option<String>>> = const { RefCell::new(VecDeque::new()) };
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Command {
    NewWindow,
    NewTab,
    CloseActive,
    Close(usize),
    Select(usize),
    Cycle(bool),
    Reopen,
    TabList,
    Address,
    Search,
    Submit,
    Escape,
    Home,
    Back,
    Forward,
    Reload,
    Refresh,
    Bookmark,
    Downloads,
    Menu,
    Settings,
    Userscripts,
    Extensions,
    InstallExtension,
    PinExtension(crate::state::PinnedExtension),
    Extension(extensions::Action),
    OpenExtensionLink(String),
    AddSite,
    ToggleBookmarkRail,
    ShowSavedSites,
    ScrollBookmarks(i32),
    OpenBookmark(usize),
    OpenRecent(usize),
    OpenAddress(String),
    ToggleSleep,
    ToggleRelease,
    KeepLoaded(usize),
    Unload(usize),
    UnloadInactive,
    RemoveBookmark(String),
    ClearHistory,
    Fullscreen,
    About,
}

enum Event {
    Environment(Result<Environment>),
    Controller(usize, Result<PendingController>),
    NavigationStarted(usize, u64),
    NavigationCompleted(usize, u64, bool),
    PageChanged(usize),
    FaviconChanged(usize),
    FaviconReady(String, favicon::Pixels),
    FaviconCached,
    Popup(Popup),
    PopupClosed(usize),
    ProcessFailed(usize, bool),
    FullscreenChanged(usize),
    DownloadStarted(Download),
    DownloadChanged(usize),
    AudioChanged(usize),
    Suspended(usize, bool),
    ReleaseChecked(usize, usize, bool),
    ProfileChanged,
    AppearanceChanged,
    BookmarkRailChanged,
    SavedSitesChanged,
    UserscriptsChanged,
    UserscriptError(usize),
    Extensions(extensions::Result<extensions::Outcome>),
    StoreInstall(usize, String),
    ExtensionPinsChanged,
    Command(Command),
}

pub fn run() {
    if let Err(error) = run_inner() {
        notify(HWND::default(), &error.to_string());
    }
}

fn run_inner() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1).peekable();
    let _com = Apartment::initialize()?;
    if args.peek().is_some_and(|arg| arg == "--create-shortcut") {
        args.next();
        let path = args
            .next()
            .filter(|_| args.next().is_none())
            .ok_or("Usage: still --create-shortcut PATH")?;
        return shell::create_shortcut(PathBuf::from(path));
    }
    let (directory, address) = launch_options(args)?;
    let Some((directory, lock, channel)) = instance::claim(directory, address.as_deref())? else {
        return Ok(());
    };
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(shell::APP_ID)?;
        InitCommonControls();
    }

    let instance = HINSTANCE(unsafe { GetModuleHandleW(None)? }.0);
    let window_class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
        hIcon: load_app_icon(instance, unsafe { GetSystemMetrics(SM_CXICON) })?,
        hIconSm: load_app_icon(instance, unsafe { GetSystemMetrics(SM_CXSMICON) })?,
        hInstance: instance,
        lpszClassName: WINDOW_CLASS,
        lpfnWndProc: Some(window_proc),
        ..Default::default()
    };
    if unsafe { RegisterClassExW(&window_class) } == 0 {
        return Err(windows::core::Error::from_thread().into());
    }

    let (profile, sessions) = Profile::read(directory, lock);
    let profile = Rc::new(profile);
    PROFILE.with(|slot| slot.replace(Some(Rc::clone(&profile))));
    let broker = instance::broker(instance, &channel)?;
    BROKER.with(|slot| slot.set(broker));
    let mut address = address;
    let mut last_window = HWND::default();
    for session in sessions {
        last_window = open_window(instance, &profile, session, address.take())?;
    }
    if let Some(error) = &profile.save_error {
        notify(last_window, error);
    }

    let mut message = MSG::default();
    let result = loop {
        let result = unsafe { GetMessageW(&mut message, None, 0, 0) }.0;
        if result <= 0 {
            break if result < 0 {
                Err(windows::core::Error::from_thread())
            } else {
                Ok(())
            };
        }
        if ui::userscripts_window::dispatch(&message) {
            continue;
        }
        if matches!(message.message, WM_KEYDOWN | WM_SYSKEYDOWN) {
            let root = unsafe { GetAncestor(message.hwnd, GA_ROOT) };
            let handled = with_browser(root, |browser| {
                let input = [browser.ui.address, browser.ui.search].contains(&message.hwnd);
                if !input && message.hwnd != root {
                    return false;
                }
                let key = message.wParam.0 as u32;
                if input && message.message == WM_KEYDOWN {
                    if matches!(key, 0x26 | 0x28)
                        && [VK_CONTROL, VK_MENU, VK_SHIFT]
                            .iter()
                            .all(|modifier| unsafe { GetKeyState(i32::from(modifier.0)) } >= 0)
                        && browser.move_search_selection(message.hwnd, key == 0x28)
                    {
                        return true;
                    }
                    if key == 0x0d && browser.submit_search_suggestion(None) {
                        return true;
                    }
                }
                let command = if key == 0x0d {
                    if input {
                        Some(Command::Submit)
                    } else {
                        browser.focused_saved_command()
                    }
                } else {
                    shortcut(key)
                };
                if let Some(command) = command {
                    browser.command(command);
                    return true;
                }
                false
            });
            if handled == Some(true) {
                continue;
            }
        }
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    };
    userscript_network::shutdown();
    BROKER.with(|slot| slot.set(HWND::default()));
    unsafe {
        let _ = DestroyWindow(broker);
    }
    drop(WINDOWS.with(|windows| std::mem::take(&mut *windows.borrow_mut())));
    drop(EVENTS.with(|events| std::mem::take(&mut *events.borrow_mut())));
    PROFILE.with(|slot| slot.replace(None));
    Ok(result?)
}

fn open_window(
    instance: HINSTANCE,
    profile: &Rc<Profile>,
    session: SavedWindow,
    address: Option<String>,
) -> Result<HWND> {
    let mut bounds = initial_window_bounds();
    let offset = WINDOWS.with(|windows| (windows.borrow().len() % 4) as i32 * 22);
    if bounds.left != CW_USEDEFAULT {
        bounds.left += offset;
        bounds.top += offset;
    }
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            WINDOW_CLASS,
            w!("Still"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            bounds.left,
            bounds.top,
            bounds.right,
            bounds.bottom,
            None,
            None,
            Some(instance),
            None,
        )?
    };
    ui::dark_titlebar(hwnd);

    let ui = match Ui::new(hwnd, instance, unsafe { GetDpiForWindow(hwnd) }) {
        Ok(ui) => ui,
        Err(error) => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return Err(error);
        }
    };
    let browser = Browser::new(ui, Rc::clone(profile), session);
    WINDOWS.with(|windows| {
        windows
            .borrow_mut()
            .insert(hwnd.0 as usize, Rc::new(RefCell::new(browser)))
    });
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
    }
    with_browser(hwnd, |browser| browser.start(address));
    Ok(hwnd)
}

fn request_window(address: Option<String>) {
    let broker = BROKER.with(Cell::get);
    if unsafe { PostMessageW(Some(broker), NEW_WINDOW_MESSAGE, WPARAM(0), LPARAM(0)) }.is_ok() {
        WINDOW_REQUESTS.with(|pending| pending.borrow_mut().push_back(address));
    }
}

fn open_requested_window() {
    let Some(address) = WINDOW_REQUESTS.with(|pending| pending.borrow_mut().pop_front()) else {
        return;
    };
    let Some(profile) = PROFILE.with(|slot| slot.borrow().clone()) else {
        return;
    };
    let result = unsafe { GetModuleHandleW(None) }
        .map(|module| HINSTANCE(module.0))
        .and_then(|instance| open_window(instance, &profile, SavedWindow::default(), address));
    match result {
        Ok(hwnd) => {
            unsafe {
                let _ = SetForegroundWindow(hwnd);
            }
            with_browser(hwnd, |browser| browser.schedule_save());
        }
        Err(error) => notify(
            HWND::default(),
            &format!("Couldn't open a Still window.\n\n{error}"),
        ),
    }
}

fn initial_window_bounds() -> RECT {
    let mut monitor = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let found = unsafe {
        GetMonitorInfoW(
            MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY),
            &mut monitor,
        )
    }
    .as_bool();
    if !found {
        return RECT {
            left: CW_USEDEFAULT,
            top: CW_USEDEFAULT,
            right: 1240,
            bottom: 820,
        };
    }
    let work = monitor.rcWork;
    let width = (work.right - work.left - 48).clamp(440, 1240);
    let height = (work.bottom - work.top - 48).clamp(480, 820);
    RECT {
        left: (work.left + work.right - width) / 2,
        top: (work.top + work.bottom - height) / 2,
        right: width,
        bottom: height,
    }
}

fn launch_options(
    arguments: impl Iterator<Item = OsString>,
) -> std::result::Result<(PathBuf, Option<String>), String> {
    let mut directory = None;
    let mut address = None;
    let mut arguments = arguments;
    while let Some(argument) = arguments.next() {
        if argument == "--profile" && directory.is_none() {
            directory = Some(PathBuf::from(
                arguments
                    .next()
                    .ok_or("Supply a directory after --profile.")?,
            ));
        } else if address.is_none() && !argument.to_string_lossy().starts_with('-') {
            address = Some(
                argument
                    .into_string()
                    .map_err(|_| "The address must be valid Unicode.")?,
            );
        } else {
            return Err("Usage: still [--profile DIRECTORY] [ADDRESS]".into());
        }
    }
    let directory = directory
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA").map(|path| PathBuf::from(path).join("StillBrowser"))
        })
        .ok_or("LOCALAPPDATA is unavailable. Launch Still with --profile DIRECTORY.")?;
    Ok((directory, address))
}

struct Apartment;

impl Apartment {
    fn initialize() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        }
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_ERASEBKGND => return LRESULT(1),
        EXTENSION_DOWNLOAD_MESSAGE => {
            with_browser(hwnd, Browser::extension_downloaded);
            return LRESULT(0);
        }
        WM_PAINT => {
            if with_browser(hwnd, |browser| browser.paint()).is_none() {
                let mut paint = PAINTSTRUCT::default();
                unsafe {
                    BeginPaint(hwnd, &mut paint);
                    let _ = EndPaint(hwnd, &paint);
                }
            }
            return LRESULT(0);
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
            return LRESULT(ui::edit_brush(
                HDC(wparam.0 as *mut _),
                ui::window_palette(hwnd),
            ));
        }
        WM_SIZE => {
            with_browser(hwnd, |browser| {
                browser.resized(wparam.0 == SIZE_MINIMIZED as usize)
            });
            return LRESULT(0);
        }
        WM_MOVE => {
            with_browser(hwnd, |browser| browser.moved());
        }
        WM_ACTIVATE if wparam.0 as u16 == WA_INACTIVE as u16 => {
            with_browser(hwnd, |browser| browser.ui.dismiss_searches());
        }
        WM_GETMINMAXINFO => {
            let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;
            let limits = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            limits.ptMinTrackSize = POINT {
                x: 440 * dpi / 96,
                y: 480 * dpi / 96,
            };
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            let bounds = unsafe { *(lparam.0 as *const RECT) };
            with_browser(hwnd, |browser| browser.ui.set_dpi(wparam.0 as u16 as u32));
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    bounds.left,
                    bounds.top,
                    bounds.right - bounds.left,
                    bounds.bottom - bounds.top,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
            return LRESULT(0);
        }
        WM_COMMAND => {
            let id = wparam.0 as u16;
            let notification = (wparam.0 >> 16) as u32;
            if matches!(id, ui::ADDRESS_ID | ui::SEARCH_ID) {
                with_browser(hwnd, |browser| match notification {
                    EN_SETFOCUS => browser.ui.invalidate(),
                    EN_KILLFOCUS => {
                        browser.ui.dismiss_searches();
                        browser.ui.invalidate();
                    }
                    EN_CHANGE => browser.refresh_searches(HWND(lparam.0 as *mut _), false),
                    _ => {}
                });
                return LRESULT(0);
            }
        }
        WM_MOUSEMOVE => {
            with_browser(hwnd, |browser| browser.pointer(Some(ui::point_at(lparam))));
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            with_browser(hwnd, |browser| browser.pointer(None));
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let position = ui::point_at(lparam);
            let delta = (wparam.0 >> 16) as i16;
            if with_browser(hwnd, |browser| {
                browser.bookmark_wheel(position, i32::from(delta))
            }) == Some(true)
            {
                return LRESULT(0);
            }
        }
        WM_LBUTTONDOWN => {
            with_browser(hwnd, |browser| {
                browser.ui.dismiss_searches();
                browser.press(ui::point_at(lparam));
            });
            return LRESULT(0);
        }
        WM_LBUTTONUP | WM_MBUTTONUP => {
            with_browser(hwnd, |browser| {
                browser.release(ui::point_at(lparam), message == WM_MBUTTONUP)
            });
            return LRESULT(0);
        }
        WM_CAPTURECHANGED => {
            with_browser(hwnd, |browser| browser.ui.pressed = None);
            return LRESULT(0);
        }
        WM_CONTEXTMENU => {
            if HWND(wparam.0 as *mut _) == hwnd {
                with_browser(hwnd, |browser| browser.context_menu(ui::point_at(lparam)));
                return LRESULT(0);
            }
        }
        WM_TIMER => {
            with_browser(hwnd, |browser| browser.timer(wparam.0));
            return LRESULT(0);
        }
        EVENT_MESSAGE => {
            with_browser(hwnd, |browser| {
                while let Some(event) = EVENTS.with(|events| {
                    events
                        .borrow_mut()
                        .get_mut(&(hwnd.0 as usize))
                        .and_then(VecDeque::pop_front)
                }) {
                    browser.event(event);
                }
            });
            return LRESULT(0);
        }
        WM_CLOSE => {
            if ui::userscripts_window::close_for(hwnd)
                && with_browser(hwnd, |browser| browser.close_window()).unwrap_or(false)
            {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            let closed = WINDOWS.with(|windows| windows.borrow_mut().remove(&(hwnd.0 as usize)));
            if let Some(closed) = closed {
                drop(closed);
                let events = EVENTS.with(|events| events.borrow_mut().remove(&(hwnd.0 as usize)));
                for event in events.into_iter().flatten() {
                    discard_event(event);
                }
                if WINDOWS.with(|windows| windows.borrow().is_empty()) {
                    unsafe {
                        PostQuitMessage(0);
                    }
                }
            }
            return LRESULT(0);
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn with_browser<T>(hwnd: HWND, action: impl FnOnce(&mut Browser) -> T) -> Option<T> {
    let id = hwnd.0 as usize;
    let browser = WINDOWS.with(|windows| windows.borrow().get(&id).cloned())?;
    let result = {
        let mut browser = browser.try_borrow_mut().ok()?;
        action(&mut browser)
    };
    if EVENTS.with(|events| {
        events
            .borrow()
            .get(&id)
            .is_some_and(|queue| !queue.is_empty())
    }) {
        unsafe {
            let _ = PostMessageW(Some(hwnd), EVENT_MESSAGE, WPARAM(0), LPARAM(0));
        }
    }
    Some(result)
}

fn notify_other_windows(owner: HWND, event: impl Fn() -> Event) {
    let windows = WINDOWS.with(|windows| windows.borrow().keys().copied().collect::<Vec<_>>());
    for id in windows {
        if id != owner.0 as usize {
            post_event(HWND(id as *mut _), event());
        }
    }
}

fn collect_site_icons(broker: HWND) {
    PROFILE.with(|slot| {
        let profile = slot.borrow();
        let Some(profile) = profile.as_ref() else {
            return;
        };
        let (changed, finished) = profile
            .icons
            .borrow_mut()
            .collect(broker, |origin| profile.has_site_origin(origin));
        if finished {
            profile.save_icons();
        }
        if changed {
            notify_other_windows(HWND::default(), || Event::FaviconCached);
        }
    });
}

fn post_event(hwnd: HWND, event: Event) {
    // COM callbacks and native dispatch both run on this window's STA thread.
    let rejected = EVENTS.with(|events| {
        let mut events = events.borrow_mut();
        let queue = events.entry(hwnd.0 as usize).or_default();
        if queue.is_empty()
            && unsafe { PostMessageW(Some(hwnd), EVENT_MESSAGE, WPARAM(0), LPARAM(0)) }.is_err()
        {
            return Some(event);
        }
        queue.push_back(event);
        None
    });
    if let Some(event) = rejected {
        discard_event(event);
    }
}

fn discard_event(event: Event) {
    if let Event::Controller(_, Ok(controller)) = event {
        controller.close();
    }
}

fn load_app_icon(instance: HINSTANCE, size: i32) -> Result<HICON> {
    const STILL_ICON_RESOURCE: PCWSTR = PCWSTR(101 as *const u16);
    let icon = unsafe {
        LoadImageW(
            Some(instance),
            STILL_ICON_RESOURCE,
            IMAGE_ICON,
            size,
            size,
            LR_DEFAULTCOLOR,
        )?
    };
    Ok(HICON(icon.0))
}

fn shortcut(key: u32) -> Option<Command> {
    let pressed = |key: u16| (unsafe { GetKeyState(i32::from(key)) }) < 0;
    let ctrl = pressed(VK_CONTROL.0);
    let alt = pressed(VK_MENU.0);
    let shift = pressed(VK_SHIFT.0);
    match (key, ctrl, alt, shift) {
        (0x4e, true, false, false) => Some(Command::NewWindow),
        (0x54, true, false, true) => Some(Command::Reopen),
        (0x54, true, false, false) => Some(Command::NewTab),
        (0x57, true, false, false) => Some(Command::CloseActive),
        (0x4c, true, false, false) | (0x44, false, true, false) => Some(Command::Address),
        (0x52, true, false, false) | (0x74, false, false, false) => Some(Command::Refresh),
        (0x44, true, false, false) => Some(Command::Bookmark),
        (0x42, true, false, true) => Some(Command::ToggleBookmarkRail),
        (0x55, true, false, true) => Some(Command::Userscripts),
        (0x24, false, true, true) => Some(Command::ShowSavedSites),
        (0x4a, true, false, false) => Some(Command::Downloads),
        (0x09, true, false, reverse) => Some(Command::Cycle(reverse)),
        (0x31..=0x38, true, false, false) => Some(Command::Select((key - 0x31) as usize)),
        (0x39, true, false, false) => Some(Command::Select(usize::MAX)),
        (0x24, false, true, false) => Some(Command::Home),
        (0x25, false, true, false) => Some(Command::Back),
        (0x27, false, true, false) => Some(Command::Forward),
        (0x46, false, true, false) | (0x79, false, false, false) => Some(Command::Menu),
        (0x7a, false, false, false) => Some(Command::Fullscreen),
        (0x1b, false, false, false) => Some(Command::Escape),
        _ => None,
    }
}

fn wide(value: &str) -> Vec<u16> {
    value
        .encode_utf16()
        .filter(|unit| *unit != 0)
        .chain([0])
        .collect()
}

fn notify(hwnd: HWND, message: &str) {
    let content = wide(message);
    unsafe {
        MessageBoxW(
            Some(hwnd),
            PCWSTR(content.as_ptr()),
            w!("Still"),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

fn confirm(hwnd: HWND, message: &str) -> bool {
    let content = wide(message);
    unsafe {
        MessageBoxW(
            Some(hwnd),
            PCWSTR(content.as_ptr()),
            w!("Still"),
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONQUESTION,
        ) == IDYES
    }
}
