use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PCWSTR;

pub enum MenuItem<C> {
    Action(String, C, bool, bool),
    Submenu(String, Vec<MenuItem<C>>),
    Separator,
}

impl<C> MenuItem<C> {
    pub fn action(label: impl Into<String>, command: C) -> Self {
        Self::Action(label.into(), command, true, false)
    }
}

pub fn menu<C>(
    hwnd: HWND,
    position: POINT,
    items: Vec<MenuItem<C>>,
    align_right: bool,
) -> Option<C> {
    unsafe {
        let root = CreatePopupMenu().ok()?;
        let mut commands = Vec::new();
        append_items(root, items, &mut commands);
        let alignment = if align_right {
            TPM_RIGHTALIGN
        } else {
            TPM_LEFTALIGN
        };
        let selected = TrackPopupMenu(
            root,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | alignment,
            position.x,
            position.y,
            Some(0),
            hwnd,
            None,
        )
        .0 as usize;
        let _ = DestroyMenu(root);
        selected
            .checked_sub(1)
            .and_then(|index| commands.into_iter().nth(index))
    }
}

fn append_items<C>(menu: HMENU, items: Vec<MenuItem<C>>, commands: &mut Vec<C>) {
    for item in items {
        unsafe {
            match item {
                MenuItem::Action(label, command, enabled, checked) => {
                    commands.push(command);
                    let flags = MF_STRING
                        | if enabled { MF_ENABLED } else { MF_GRAYED }
                        | if checked { MF_CHECKED } else { MF_UNCHECKED };
                    let label = wide(&label);
                    let _ = AppendMenuW(menu, flags, commands.len(), PCWSTR(label.as_ptr()));
                }
                MenuItem::Submenu(label, items) => {
                    if let Ok(submenu) = CreatePopupMenu() {
                        append_items(submenu, items, commands);
                        let label = wide(&label);
                        if AppendMenuW(menu, MF_POPUP, submenu.0 as usize, PCWSTR(label.as_ptr()))
                            .is_err()
                        {
                            let _ = DestroyMenu(submenu);
                        }
                    }
                }
                MenuItem::Separator => {
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                }
            }
        }
    }
}

pub fn wide(value: &str) -> Vec<u16> {
    value
        .encode_utf16()
        .filter(|unit| *unit != 0)
        .chain([0])
        .collect()
}
