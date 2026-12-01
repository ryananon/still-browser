use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver};

use windows::Win32::Foundation::{HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::UI::Controls::Dialogs::*;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, EM_REPLACESEL, EM_SETLIMITTEXT, EM_SETMARGINS, EM_SETSEL, ODS_DISABLED,
    ODS_FOCUS, ODS_SELECTED,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetKeyState, SetFocus, VK_CONTROL,
};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, PWSTR, Result, w};

use super::super::{Event, notify_other_windows, userscript_dependencies, wide};
use super::{
    Canvas, DISABLED, INVALID, MUTED, TEXT, color_brush, dark_titlebar, edit_text, make_font,
    owner_palette, rect, review_userscript, scale,
};
use crate::userscripts::{ScriptKey, Sources, Store};

const DIALOG: usize = 203;
const HEADING: i32 = 2200;
const NEW: i32 = 2201;
const IMPORT: i32 = 2202;
const LIBRARY: i32 = 2203;
const LIST: i32 = 2204;
const TITLE: i32 = 2205;
const TOGGLE: i32 = 2206;
const RULES: i32 = 2207;
const CODE_LABEL: i32 = 2208;
const EDITOR: i32 = 2209;
const STATUS: i32 = 2210;
const DELETE: i32 = 2211;
const SAVE: i32 = 2212;
const EMPTY: i32 = 2213;
const REQUIRE_READY: u32 = WM_APP + 20;
const EDITOR_LIMIT: usize = 1024 * 1024;
const CF_UNICODETEXT: u32 = 13;
const TEMPLATE: &str = "// ==UserScript==\n// @name My userscript\n// @namespace still-local\n// @match https://example.com/*\n// @run-at document-idle\n// @grant none\n// ==/UserScript==\n\n(() => {\n    'use strict';\n    // Add your code here.\n})();\n";

thread_local! {
    static OPEN: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
}

pub fn show(owner: HWND, directory: PathBuf, store: Rc<RefCell<Store>>) -> Result<()> {
    let existing = OPEN.get();
    if !existing.is_invalid() && unsafe { IsWindow(Some(existing)) }.as_bool() {
        unsafe {
            if IsIconic(existing).as_bool() {
                let _ = ShowWindow(existing, SW_RESTORE);
            }
            let _ = SetForegroundWindow(existing);
        }
        return Ok(());
    }
    let instance = HINSTANCE(unsafe { GetModuleHandleW(None)? }.0);
    // WM_INITDIALOG takes ownership before CreateDialogParamW returns.
    let mut session = Some((directory, store));
    let hwnd = unsafe {
        CreateDialogParamW(
            Some(instance),
            PCWSTR(DIALOG as *const u16),
            Some(owner),
            Some(dialog_proc),
            LPARAM(&raw mut session as isize),
        )?
    };
    OPEN.set(hwnd);
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}

pub fn dispatch(message: &MSG) -> bool {
    let dialog = OPEN.get();
    if dialog.is_invalid() || unsafe { GetAncestor(message.hwnd, GA_ROOT) } != dialog {
        return false;
    }
    if message.message == WM_KEYDOWN && unsafe { GetKeyState(i32::from(VK_CONTROL.0)) } < 0 {
        match message.wParam.0 {
            0x53 => {
                unsafe { SendMessageW(dialog, WM_COMMAND, Some(WPARAM(SAVE as usize)), None) };
                return true;
            }
            0x41 if control(dialog, EDITOR) == Some(message.hwnd) => {
                unsafe { SendMessageW(message.hwnd, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1))) };
                return true;
            }
            _ => {}
        }
    }
    unsafe { IsDialogMessageW(dialog, message) }.as_bool()
}

pub fn close_for(owner: HWND) -> bool {
    let dialog = OPEN.get();
    if dialog.is_invalid() || unsafe { GetWindow(dialog, GW_OWNER) }.ok() != Some(owner) {
        return true;
    }
    unsafe { SendMessageW(dialog, WM_CLOSE, None, None) };
    OPEN.get() != dialog
}

struct Row {
    key: ScriptKey,
    name: String,
    enabled: bool,
}

struct Fonts {
    heading: HFONT,
    title: HFONT,
    label: HFONT,
    code: HFONT,
}

impl Fonts {
    fn new(dpi: u32) -> Self {
        Self {
            heading: make_font(scale(27, dpi), 650, w!("Segoe UI")),
            title: make_font(scale(21, dpi), 650, w!("Segoe UI")),
            label: make_font(scale(14, dpi), 600, w!("Segoe UI")),
            code: make_font(scale(15, dpi), 400, w!("Consolas")),
        }
    }

    fn install(&self, dialog: HWND) {
        for (id, font) in [
            (HEADING, self.heading),
            (TITLE, self.title),
            (LIBRARY, self.label),
            (CODE_LABEL, self.label),
            (EDITOR, self.code),
        ] {
            if let Some(control) = control(dialog, id) {
                unsafe {
                    SendMessageW(
                        control,
                        WM_SETFONT,
                        Some(WPARAM(font.0 as usize)),
                        Some(LPARAM(1)),
                    )
                };
            }
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for font in [self.heading, self.title, self.label, self.code] {
            unsafe {
                let _ = DeleteObject(font.into());
            }
        }
    }
}

struct Manager {
    directory: PathBuf,
    store: Rc<RefCell<Store>>,
    fonts: Fonts,
    rows: Vec<Row>,
    selected: Option<ScriptKey>,
    is_new: bool,
    dirty: bool,
    error: bool,
    pending: Option<LibraryDownload>,
}

struct LibraryDownload {
    key: ScriptKey,
    urls: Vec<String>,
    result: Receiver<io::Result<Vec<String>>>,
}

impl Manager {
    fn refresh_list(&mut self, dialog: HWND) {
        self.rows = self
            .store
            .borrow()
            .entries()
            .map(|(key, name, enabled)| Row {
                key,
                name: name.to_owned(),
                enabled,
            })
            .collect();
        if let Some(list) = control(dialog, LIST) {
            unsafe { SendMessageW(list, LB_RESETCONTENT, None, None) };
            for row in &self.rows {
                let status = if row.enabled { "enabled" } else { "disabled" };
                let line = wide(&format!("{}, {status}", row.name));
                unsafe {
                    SendMessageW(
                        list,
                        LB_ADDSTRING,
                        None,
                        Some(LPARAM(line.as_ptr() as isize)),
                    )
                };
            }
            self.select_row(dialog);
        }
    }

    fn select_row(&self, dialog: HWND) {
        if let Some(list) = control(dialog, LIST) {
            let index = self
                .rows
                .iter()
                .position(|row| Some(&row.key) == self.selected.as_ref());
            unsafe {
                SendMessageW(
                    list,
                    LB_SETCURSEL,
                    Some(WPARAM(index.unwrap_or(usize::MAX))),
                    None,
                )
            };
        }
    }

    fn load(&mut self, dialog: HWND, selected: Option<ScriptKey>) {
        self.selected = selected;
        self.is_new = false;
        self.dirty = false;
        let source = self
            .selected
            .as_ref()
            .and_then(|key| {
                self.store
                    .borrow()
                    .script(key)
                    .map(|(source, _)| source.to_owned())
            })
            .unwrap_or_default();
        put(dialog, EDITOR, &editor_lines(&source));
        self.select_row(dialog);
        self.controls(dialog);
        self.status(dialog, "", false);
    }

    fn controls(&self, dialog: HWND) {
        let row = self
            .rows
            .iter()
            .find(|row| Some(&row.key) == self.selected.as_ref());
        let editing = row.is_some() || self.is_new;
        put(
            dialog,
            TITLE,
            row.map_or(
                if self.is_new {
                    "New userscript"
                } else {
                    "No script selected"
                },
                |row| row.name.as_str(),
            ),
        );
        if let Some(row) = row {
            put(
                dialog,
                TOGGLE,
                if row.enabled { "Disable" } else { "Enable" },
            );
        }
        for (id, visible) in [
            (EDITOR, editing),
            (CODE_LABEL, editing),
            (EMPTY, !editing),
            (TOGGLE, row.is_some()),
            (RULES, row.is_some()),
            (DELETE, row.is_some()),
        ] {
            if let Some(control) = control(dialog, id) {
                unsafe {
                    let _ = ShowWindow(control, if visible { SW_SHOW } else { SW_HIDE });
                }
            }
        }
        self.enable_save(dialog);
        unsafe {
            let _ = InvalidateRect(Some(dialog), None, false);
        }
    }

    fn enable_save(&self, dialog: HWND) {
        if let Some(save) = control(dialog, SAVE) {
            unsafe {
                let _ = EnableWindow(save, self.dirty);
            }
        }
    }

    fn status(&mut self, dialog: HWND, text: &str, error: bool) {
        self.error = error;
        put(dialog, STATUS, text);
        if let Some(status) = control(dialog, STATUS) {
            unsafe {
                let _ = InvalidateRect(Some(status), None, true);
            }
        }
    }

    fn save(&mut self, dialog: HWND) -> bool {
        if !self.dirty {
            return true;
        }
        let Some(editor) = control(dialog, EDITOR) else {
            return false;
        };
        let source = edit_text(editor).replace("\r\n", "\n");
        let (before, was_enabled) = {
            let store = self.store.borrow();
            let was_enabled = self
                .selected
                .as_ref()
                .and_then(|key| store.script(key))
                .is_some_and(|(_, enabled)| enabled);
            (store.sources(), was_enabled)
        };
        let result = self
            .store
            .borrow_mut()
            .edit(&self.directory, self.selected.as_ref(), source);
        match result {
            Ok(key) => {
                let disabled = was_enabled
                    && self
                        .store
                        .borrow()
                        .script(&key)
                        .is_some_and(|(_, enabled)| !enabled);
                self.selected = Some(key);
                self.dirty = false;
                self.is_new = false;
                self.refresh_list(dialog);
                self.controls(dialog);
                let status = if disabled {
                    "Script saved and disabled. Enable it to review the new access."
                } else {
                    "Script saved."
                };
                self.published(dialog, &before, status);
                true
            }
            Err(error) => {
                self.status(dialog, &error.to_string(), true);
                unsafe {
                    let _ = SetFocus(Some(editor));
                }
                false
            }
        }
    }

    fn leave_draft(&mut self, dialog: HWND) -> bool {
        if !self.dirty {
            return true;
        }
        let choice = unsafe {
            MessageBoxW(
                Some(dialog),
                w!("Save your changes before continuing?"),
                w!("Unsaved userscript"),
                MB_YESNOCANCEL | MB_ICONWARNING | MB_DEFBUTTON1,
            )
        };
        choice == IDNO || (choice == IDYES && self.save(dialog))
    }

    fn published(&mut self, dialog: HWND, before: &Sources, message: &str) {
        let reload = !Rc::ptr_eq(before, &self.store.borrow().sources());
        if reload {
            notify_other_windows(HWND::default(), || Event::UserscriptsChanged);
            self.status(
                dialog,
                &format!("{message} Reload matching pages to apply."),
                false,
            );
        } else {
            self.status(dialog, message, false);
        }
    }

    fn command(&mut self, dialog: HWND, id: i32, event: u32) -> bool {
        if self.pending.is_some() && matches!(id, NEW | IMPORT | SAVE | TOGGLE | DELETE | LIST) {
            return false;
        }
        match id {
            EDITOR if event == EN_CHANGE => {
                self.dirty = true;
                self.enable_save(dialog);
                self.status(dialog, "Unsaved changes", false);
            }
            LIST if event == LBN_SELCHANGE => {
                let selected = control(dialog, LIST).and_then(|list| {
                    let index = unsafe { SendMessageW(list, LB_GETCURSEL, None, None) }.0;
                    self.rows.get(index as usize).map(|row| row.key.clone())
                });
                if selected != self.selected {
                    if self.leave_draft(dialog) {
                        self.load(dialog, selected);
                    } else {
                        self.select_row(dialog);
                    }
                }
            }
            NEW if self.leave_draft(dialog) => {
                self.load(dialog, None);
                self.is_new = true;
                self.dirty = true;
                put(dialog, EDITOR, &editor_lines(TEMPLATE));
                self.controls(dialog);
                self.status(dialog, "New script will be disabled when saved.", false);
                if let Some(editor) = control(dialog, EDITOR) {
                    unsafe {
                        let _ = SetFocus(Some(editor));
                    }
                }
            }
            IMPORT => self.import(dialog),
            SAVE => {
                self.save(dialog);
            }
            TOGGLE => self.toggle(dialog),
            RULES => {
                let details = self
                    .selected
                    .as_ref()
                    .and_then(|key| self.store.borrow().details(key));
                if let Some(details) = details {
                    notify(dialog, &details);
                }
            }
            DELETE => self.delete(dialog),
            id if id == IDCANCEL.0 => return self.leave_draft(dialog),
            _ => {}
        }
        false
    }

    fn import(&mut self, dialog: HWND) {
        let Some(file) = pick_script(dialog) else {
            return;
        };
        if !self.leave_draft(dialog) {
            return;
        }
        let before = self.store.borrow().sources();
        let result = self.store.borrow_mut().import(&self.directory, &file);
        match result {
            Ok(key) => {
                self.selected = Some(key.clone());
                self.refresh_list(dialog);
                self.load(dialog, Some(key));
                self.published(dialog, &before, "Script imported and disabled.");
            }
            Err(error) => self.status(dialog, &error.to_string(), true),
        }
    }

    fn toggle(&mut self, dialog: HWND) {
        let Some(key) = self.selected.clone() else {
            return;
        };
        let Some(enabled) = self.store.borrow().script(&key).map(|(_, enabled)| enabled) else {
            return;
        };
        if !enabled {
            let activation = self.store.borrow().activation(&key);
            let Some((review, missing)) = activation else {
                return;
            };
            if let Some(review) = review {
                match review_userscript(dialog, &review) {
                    Ok(true) => {}
                    Ok(false) => return,
                    Err(error) => {
                        self.status(dialog, &error.to_string(), true);
                        return;
                    }
                }
            }
            if !missing.is_empty() {
                self.download_libraries(dialog, key, missing);
                return;
            }
        }
        self.apply_enabled(dialog, &key, !enabled, None);
    }

    fn download_libraries(&mut self, dialog: HWND, key: ScriptKey, urls: Vec<String>) {
        let (sender, result) = mpsc::channel();
        let request_urls = urls.clone();
        let target = dialog.0 as usize;
        match std::thread::Builder::new().spawn(move || {
            let result = userscript_dependencies::download(&request_urls);
            if sender.send(result).is_ok() {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(target as *mut _)),
                        REQUIRE_READY,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }) {
            Ok(_) => {
                self.pending = Some(LibraryDownload { key, urls, result });
                self.status(dialog, "Downloading required libraries…", false);
                self.enable_library_controls(dialog, false);
            }
            Err(error) => self.status(dialog, &error.to_string(), true),
        }
    }

    fn enable_library_controls(&self, dialog: HWND, enabled: bool) {
        for id in [NEW, IMPORT, TOGGLE, DELETE, LIST, EDITOR] {
            if let Some(control) = control(dialog, id) {
                unsafe {
                    let _ = EnableWindow(control, enabled);
                }
            }
        }
        if enabled {
            self.enable_save(dialog);
        } else if let Some(control) = control(dialog, SAVE) {
            unsafe {
                let _ = EnableWindow(control, false);
            }
        }
    }

    fn libraries_downloaded(&mut self, dialog: HWND) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        self.enable_library_controls(dialog, true);
        match pending.result.try_recv() {
            Ok(Ok(libraries)) => {
                self.apply_enabled(dialog, &pending.key, true, Some((pending.urls, libraries)))
            }
            Ok(Err(error)) => self.status(dialog, &error.to_string(), true),
            Err(error) => self.status(dialog, &error.to_string(), true),
        }
    }

    fn apply_enabled(
        &mut self,
        dialog: HWND,
        key: &ScriptKey,
        enabled: bool,
        libraries: Option<(Vec<String>, Vec<String>)>,
    ) {
        let before = self.store.borrow().sources();
        let result = self
            .store
            .borrow_mut()
            .set_enabled(&self.directory, key, enabled, libraries);
        match result {
            Ok(()) => {
                self.refresh_list(dialog);
                self.controls(dialog);
                let state = if enabled { "Enabled." } else { "Disabled." };
                let message = if self.dirty {
                    format!("{state} Code edits are unsaved.")
                } else {
                    state.to_owned()
                };
                self.published(dialog, &before, &message);
            }
            Err(error) => self.status(dialog, &error.to_string(), true),
        }
    }

    fn delete(&mut self, dialog: HWND) {
        let Some(key) = self.selected.as_ref() else {
            return;
        };
        let message = if self.dirty {
            w!("Delete this userscript and discard its unsaved edits?")
        } else {
            w!("Delete this userscript from Still?")
        };
        if unsafe {
            MessageBoxW(
                Some(dialog),
                message,
                w!("Delete userscript"),
                MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2,
            )
        } != IDOK
        {
            return;
        }
        let before = self.store.borrow().sources();
        let result = self.store.borrow_mut().remove(&self.directory, key);
        match result {
            Ok(()) => {
                self.refresh_list(dialog);
                self.load(dialog, self.rows.first().map(|row| row.key.clone()));
                self.published(dialog, &before, "Script deleted.");
            }
            Err(error) => self.status(dialog, &error.to_string(), true),
        }
    }
}

unsafe extern "system" fn dialog_proc(
    dialog: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> isize {
    unsafe {
        if message == WM_INITDIALOG {
            let data = &mut *(lparam.0 as *mut Option<(PathBuf, Rc<RefCell<Store>>)>);
            let Some((directory, store)) = data.take() else {
                return 0;
            };
            let fonts = Fonts::new(GetDpiForWindow(dialog));
            fonts.install(dialog);
            let manager = Rc::new(RefCell::new(Manager {
                directory,
                store,
                fonts,
                rows: Vec::new(),
                selected: None,
                is_new: false,
                dirty: false,
                error: false,
                pending: None,
            }));
            SetWindowLongPtrW(
                dialog,
                GWLP_USERDATA,
                Rc::into_raw(Rc::clone(&manager)) as isize,
            );
            dark_titlebar(dialog);
            if let Ok(owner) = GetWindow(dialog, GW_OWNER) {
                for (kind, index) in [(ICON_SMALL, GCLP_HICONSM), (ICON_BIG, GCLP_HICON)] {
                    let icon = GetClassLongPtrW(owner, index);
                    if icon != 0 {
                        SendMessageW(
                            dialog,
                            WM_SETICON,
                            Some(WPARAM(kind as usize)),
                            Some(LPARAM(icon as isize)),
                        );
                    }
                }
            }
            if let Some(editor) = control(dialog, EDITOR) {
                SendMessageW(editor, EM_SETLIMITTEXT, Some(WPARAM(EDITOR_LIMIT)), None);
                let _ = SetWindowSubclass(editor, Some(editor_proc), EDITOR as usize, 0);
            }
            let mut manager = manager.borrow_mut();
            layout(dialog);
            manager.refresh_list(dialog);
            let first = manager.rows.first().map(|row| row.key.clone());
            manager.load(dialog, first);
            return 1;
        }
        if message == WM_GETMINMAXINFO {
            let limits = &mut *(lparam.0 as *mut MINMAXINFO);
            let dpi = GetDpiForWindow(dialog).max(96);
            limits.ptMinTrackSize.x = scale(820, dpi);
            limits.ptMinTrackSize.y = scale(500, dpi);
            return 1;
        }
        let pointer = GetWindowLongPtrW(dialog, GWLP_USERDATA) as *const RefCell<Manager>;
        if pointer.is_null() {
            return 0;
        }
        if message == WM_NCDESTROY {
            SetWindowLongPtrW(dialog, GWLP_USERDATA, 0);
            if OPEN.get() == dialog {
                OPEN.set(HWND::default());
            }
            drop(Rc::from_raw(pointer));
            return 0;
        }
        Rc::increment_strong_count(pointer);
        let session = Rc::from_raw(pointer);
        let palette = owner_palette(dialog);
        match message {
            REQUIRE_READY => {
                if let Ok(mut manager) = session.try_borrow_mut() {
                    manager.libraries_downloaded(dialog);
                }
            }
            WM_SIZE => {
                layout(dialog);
            }
            WM_DPICHANGED => {
                if let Ok(mut manager) = session.try_borrow_mut() {
                    let old =
                        std::mem::replace(&mut manager.fonts, Fonts::new(GetDpiForWindow(dialog)));
                    manager.fonts.install(dialog);
                    drop(old);
                }
                return 0;
            }
            WM_ERASEBKGND => return 1,
            WM_PAINT => paint(dialog),
            WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
                return color_brush(HDC(wparam.0 as *mut _), TEXT, palette.field);
            }
            WM_CTLCOLORSTATIC => {
                let id = GetDlgCtrlID(HWND(lparam.0 as *mut _));
                let ink = match id {
                    STATUS if session.try_borrow().is_ok_and(|manager| manager.error) => INVALID,
                    LIBRARY | CODE_LABEL | STATUS | EMPTY => MUTED,
                    _ => TEXT,
                };
                return color_brush(HDC(wparam.0 as *mut _), ink, palette.base);
            }
            WM_DRAWITEM => {
                let item = &*(lparam.0 as *const DRAWITEMSTRUCT);
                if item.CtlID as i32 == LIST {
                    if let Ok(manager) = session.try_borrow() {
                        draw_row(dialog, item, &manager);
                    }
                } else {
                    draw_button(dialog, item);
                }
            }
            WM_COMMAND | WM_CLOSE => {
                let id = if message == WM_CLOSE {
                    IDCANCEL.0
                } else {
                    i32::from(wparam.0 as u16)
                };
                let close = session
                    .try_borrow_mut()
                    .is_ok_and(|mut manager| manager.command(dialog, id, (wparam.0 >> 16) as u32));
                if close {
                    let _ = DestroyWindow(dialog);
                }
            }
            _ => return 0,
        }
    }
    1
}

fn layout(dialog: HWND) {
    let dpi = unsafe { GetDpiForWindow(dialog) }.max(96);
    let s = |value| scale(value, dpi);
    let mut bounds = RECT::default();
    if unsafe { GetClientRect(dialog, &mut bounds) }.is_err()
        || bounds.right < s(650)
        || bounds.bottom < s(380)
    {
        return;
    }
    let left = s(26);
    let right = bounds.right - left;
    let top = s(22);
    let panel = left + s(254);
    let footer = bounds.bottom - s(58);
    let place = |id, x, y, width, height| {
        if let Some(control) = control(dialog, id) {
            unsafe {
                let _ = MoveWindow(control, x, y, width, height, true);
            }
        }
    };
    place(HEADING, left, top, s(310), s(40));
    place(NEW, right - s(242), top, s(112), s(37));
    place(IMPORT, right - s(120), top, s(120), s(37));
    place(LIBRARY, left, s(83), s(222), s(23));
    place(LIST, left + s(1), s(114), s(223), footer - s(124));
    place(TITLE, panel, s(78), right - panel - s(215), s(29));
    place(TOGGLE, right - s(202), s(74), s(89), s(34));
    place(RULES, right - s(104), s(74), s(104), s(34));
    place(CODE_LABEL, panel, s(119), s(220), s(22));
    place(
        EDITOR,
        panel + s(7),
        s(152),
        right - panel - s(14),
        footer - s(167),
    );
    place(EMPTY, panel, s(133), right - panel, s(26));
    place(DELETE, panel, footer, s(94), s(36));
    place(
        STATUS,
        panel + s(108),
        footer + s(9),
        right - panel - s(250),
        s(23),
    );
    place(SAVE, right - s(131), footer, s(131), s(36));
    if let Some(list) = control(dialog, LIST) {
        unsafe {
            SendMessageW(
                list,
                LB_SETITEMHEIGHT,
                Some(WPARAM(0)),
                Some(LPARAM(s(43) as isize)),
            )
        };
    }
    if let Some(editor) = control(dialog, EDITOR) {
        unsafe {
            SendMessageW(
                editor,
                EM_SETMARGINS,
                Some(WPARAM(3)),
                Some(LPARAM((s(7) << 16 | s(7)) as isize)),
            )
        };
    }
    unsafe {
        let _ = InvalidateRect(Some(dialog), None, false);
    }
}

fn paint(dialog: HWND) {
    let mut render = PAINTSTRUCT::default();
    unsafe {
        let dc = BeginPaint(dialog, &mut render);
        let palette = owner_palette(dialog);
        let dpi = GetDpiForWindow(dialog);
        let canvas = Canvas { dc, dpi, palette };
        canvas.fill(render.rcPaint, palette.base);
        let mut bounds = RECT::default();
        let _ = GetClientRect(dialog, &mut bounds);
        let s = |value| scale(value, dpi);
        canvas.fill(
            rect(s(26), s(67), bounds.right - s(26), s(68)),
            palette.border,
        );
        canvas.rounded(
            rect(s(26), s(113), s(251), bounds.bottom - s(66)),
            4,
            palette.field,
            Some(palette.border),
        );
        if control(dialog, EDITOR).is_some_and(|editor| IsWindowVisible(editor).as_bool()) {
            canvas.rounded(
                rect(s(280), s(144), bounds.right - s(26), bounds.bottom - s(68)),
                8,
                palette.field,
                Some(palette.border),
            );
        }
        let _ = EndPaint(dialog, &render);
    }
}

fn draw_row(dialog: HWND, item: &DRAWITEMSTRUCT, manager: &Manager) {
    let dpi = unsafe { GetDpiForWindow(dialog) };
    let palette = owner_palette(dialog);
    let canvas = Canvas {
        dc: item.hDC,
        dpi,
        palette,
    };
    canvas.fill(item.rcItem, palette.field);
    let Some(row) = manager.rows.get(item.itemID as usize) else {
        return;
    };
    let s = |value| scale(value, dpi);
    let b = item.rcItem;
    let selected = item.itemState.0 & ODS_SELECTED.0 != 0;
    if selected {
        canvas.rounded(
            rect(b.left + s(3), b.top + s(3), b.right - s(3), b.bottom - s(3)),
            7,
            palette.hover,
            None,
        );
    }
    let label_width = s(60);
    canvas.text(
        &row.name,
        rect(b.left + s(11), b.top, b.right - label_width, b.bottom),
        manager.fonts.label,
        TEXT,
        false,
    );
    canvas.text(
        if row.enabled { "Enabled" } else { "Off" },
        rect(b.right - label_width, b.top, b.right - s(6), b.bottom),
        HFONT(unsafe { SendMessageW(dialog, WM_GETFONT, None, None) }.0 as *mut _),
        if row.enabled { palette.accent } else { MUTED },
        true,
    );
}

fn draw_button(dialog: HWND, item: &DRAWITEMSTRUCT) {
    let palette = owner_palette(dialog);
    let canvas = Canvas {
        dc: item.hDC,
        dpi: unsafe { GetDpiForWindow(dialog) },
        palette,
    };
    let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
    let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
    let focused = item.itemState.0 & ODS_FOCUS.0 != 0;
    let primary = !disabled && matches!(item.CtlID as i32, SAVE | IMPORT);
    let background = if primary {
        if pressed { TEXT } else { palette.accent }
    } else if pressed {
        palette.hover
    } else {
        palette.field
    };
    let ink = if disabled {
        DISABLED
    } else if primary {
        palette.base
    } else if item.CtlID as i32 == DELETE {
        INVALID
    } else {
        TEXT
    };
    let border = if focused {
        if primary { TEXT } else { palette.accent }
    } else {
        palette.border
    };
    canvas.fill(item.rcItem, palette.base);
    canvas.rounded(item.rcItem, 8, background, Some(border));
    let font = HFONT(unsafe { SendMessageW(dialog, WM_GETFONT, None, None) }.0 as *mut _);
    canvas.text(&edit_text(item.hwndItem), item.rcItem, font, ink, true);
}

fn control(dialog: HWND, id: i32) -> Option<HWND> {
    unsafe { GetDlgItem(Some(dialog), id) }.ok()
}

fn put(dialog: HWND, id: i32, value: &str) {
    let text = wide(value);
    unsafe {
        let _ = SetDlgItemTextW(dialog, id, PCWSTR(text.as_ptr()));
    }
}

fn editor_lines(source: &str) -> String {
    source
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n")
}

unsafe extern "system" fn editor_proc(
    editor: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        if message == WM_NCDESTROY {
            let _ = RemoveWindowSubclass(editor, Some(editor_proc), id);
        } else if message == WM_PASTE
            && let Some(text) = clipboard_text(editor)
        {
            let text = wide(&editor_lines(&text));
            return SendMessageW(
                editor,
                EM_REPLACESEL,
                Some(WPARAM(1)),
                Some(LPARAM(text.as_ptr() as isize)),
            );
        } else if message == WM_CHAR && wparam.0 == b'\n' as usize {
            return DefSubclassProc(editor, message, WPARAM(b'\r' as usize), lparam);
        }
        DefSubclassProc(editor, message, wparam, lparam)
    }
}

fn clipboard_text(editor: HWND) -> Option<String> {
    unsafe {
        OpenClipboard(Some(editor)).ok()?;
        let text = (|| {
            let handle = HGLOBAL(GetClipboardData(CF_UNICODETEXT).ok()?.0);
            let length = (GlobalSize(handle) / size_of::<u16>()).min(EDITOR_LIMIT + 1);
            let pointer = GlobalLock(handle).cast::<u16>();
            if pointer.is_null() {
                return None;
            }
            let contents = std::slice::from_raw_parts(pointer, length);
            let text = contents
                .iter()
                .position(|&unit| unit == 0)
                .map(|end| String::from_utf16_lossy(&contents[..end]));
            let _ = GlobalUnlock(handle);
            text
        })();
        let _ = CloseClipboard();
        text
    }
}

pub fn notify(owner: HWND, message: &str) {
    let message = wide(message);
    unsafe {
        MessageBoxW(
            Some(owner),
            PCWSTR(message.as_ptr()),
            w!("Still Userscripts"),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

fn pick_script(owner: HWND) -> Option<PathBuf> {
    let mut path = vec![0u16; 32_768];
    let mut picker = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: w!("JavaScript userscripts (*.user.js;*.js)\0*.user.js;*.js\0"),
        lpstrFile: PWSTR(path.as_mut_ptr()),
        nMaxFile: path.len() as u32,
        lpstrTitle: w!("Import a userscript"),
        Flags: OFN_EXPLORER
            | OFN_FILEMUSTEXIST
            | OFN_PATHMUSTEXIST
            | OFN_NOCHANGEDIR
            | OFN_DONTADDTORECENT,
        ..Default::default()
    };
    if !unsafe { GetOpenFileNameW(&mut picker) }.as_bool() {
        return None;
    }
    let length = path.iter().position(|&unit| unit == 0)?;
    Some(PathBuf::from(OsString::from_wide(&path[..length])))
}
