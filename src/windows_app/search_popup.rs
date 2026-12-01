use std::cell::{OnceCell, RefCell};
use std::rc::Rc;

use super::*;
use crate::windows_app::with_browser;

const CLASS: PCWSTR = w!("StillSearchSuggestions");

thread_local! {
    static REGISTERED: OnceCell<bool> = const { OnceCell::new() };
}

pub(super) struct SearchPopup {
    window: HWND,
    content: Rc<RefCell<Content>>,
}

struct Content {
    queries: Vec<String>,
    selected: Option<usize>,
    dpi: u32,
    font: HFONT,
    small: HFONT,
    palette: &'static Palette,
}

impl Content {
    fn header(&self) -> i32 {
        scale(27, self.dpi)
    }

    fn row_height(&self) -> i32 {
        scale(32, self.dpi)
    }
}

impl SearchPopup {
    pub(super) fn show(popup: &mut Option<Self>, ui: &Ui, anchor: RECT, queries: Vec<String>) {
        let mut content = Content {
            queries,
            selected: None,
            dpi: ui.dpi,
            font: ui.font,
            small: ui.small,
            palette: theme_palette(ui.appearance.theme),
        };
        let Some(bounds) = popup_bounds(ui.hwnd, anchor, &mut content) else {
            *popup = None;
            return;
        };
        if let Some(popup) = popup {
            popup.content.replace(content);
        } else {
            *popup = Self::create(ui.hwnd, content).ok();
        }
        if let Some(popup) = popup {
            unsafe {
                let _ = SetWindowPos(
                    popup.window,
                    Some(HWND_TOP),
                    bounds.left,
                    bounds.top,
                    bounds.right - bounds.left,
                    bounds.bottom - bounds.top,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                let _ = InvalidateRect(Some(popup.window), None, false);
            }
        }
    }

    fn create(owner: HWND, content: Content) -> Result<Self> {
        let instance = HINSTANCE(unsafe { GetModuleHandleW(None)? }.0);
        if !REGISTERED.with(|registered| {
            *registered.get_or_init(|| unsafe {
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(window_proc),
                    hInstance: instance,
                    lpszClassName: CLASS,
                    hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(),
                    ..Default::default()
                }) != 0
            })
        }) {
            return Err(Error::from_thread());
        }
        let content = Rc::new(RefCell::new(content));
        let window = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                CLASS,
                w!("Recent searches"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                Some(owner),
                None,
                Some(instance),
                Some(Rc::as_ptr(&content).cast()),
            )?
        };
        Ok(Self { window, content })
    }

    pub(super) fn move_selection(&self, down: bool) {
        let mut content = self.content.borrow_mut();
        let count = content.queries.len();
        content.selected = Some(match (content.selected, down) {
            (None, true) => 0,
            (None, false) => count - 1,
            (Some(index), true) => (index + 1) % count,
            (Some(index), false) => (index + count - 1) % count,
        });
        drop(content);
        unsafe {
            let _ = InvalidateRect(Some(self.window), None, false);
        }
    }

    pub(super) fn choice(&self, index: Option<usize>) -> Option<String> {
        let content = self.content.borrow();
        content.queries.get(index.or(content.selected)?).cloned()
    }
}

impl Drop for SearchPopup {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.window);
        }
    }
}

fn popup_bounds(owner: HWND, anchor: RECT, content: &mut Content) -> Option<RECT> {
    if content.queries.is_empty() || anchor.right <= anchor.left || anchor.bottom <= anchor.top {
        return None;
    }
    let mut top_left = POINT {
        x: anchor.left,
        y: anchor.top,
    };
    let mut bottom_right = POINT {
        x: anchor.right,
        y: anchor.bottom,
    };
    let mut monitor = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        if !ClientToScreen(owner, &mut top_left).as_bool()
            || !ClientToScreen(owner, &mut bottom_right).as_bool()
            || !GetMonitorInfoW(
                MonitorFromPoint(top_left, MONITOR_DEFAULTTONEAREST),
                &mut monitor,
            )
            .as_bool()
        {
            return None;
        }
    }
    let gap = scale(4, content.dpi);
    let below = bottom_right.y + gap;
    let above = top_left.y - gap;
    let room_below = monitor.rcWork.bottom - below;
    let room_above = above - monitor.rcWork.top;
    let chrome = content.header() + gap;
    let desired = chrome + content.row_height() * content.queries.len() as i32;
    let place_below = room_below >= desired || room_below >= room_above;
    let room = if place_below { room_below } else { room_above };
    let count = ((room - chrome) / content.row_height()).max(0) as usize;
    content.queries.truncate(count);
    if content.queries.is_empty() {
        return None;
    }
    let height = chrome + content.row_height() * content.queries.len() as i32;
    let left = top_left.x.max(monitor.rcWork.left);
    let right = bottom_right.x.min(monitor.rcWork.right);
    if left >= right {
        return None;
    }
    let top = if place_below { below } else { above - height };
    Some(rect(left, top, right, top + height))
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match message {
            WM_NCCREATE => {
                let create = &*(lparam.0 as *const CREATESTRUCTW);
                SetWindowLongPtrW(window, GWLP_USERDATA, create.lpCreateParams as isize);
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(window, GWLP_USERDATA, 0);
            }
            WM_ERASEBKGND => return LRESULT(1),
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(window, &mut paint);
                if let Some(content) = content_for(window) {
                    let mut area = RECT::default();
                    let _ = GetClientRect(window, &mut area);
                    draw(dc, area, &content.borrow());
                }
                let _ = EndPaint(window, &paint);
                return LRESULT(0);
            }
            WM_LBUTTONUP => {
                let choice = content_for(window).and_then(|content| {
                    let content = content.borrow();
                    let y = point_at(lparam).y - content.header();
                    (y >= 0).then(|| (y / content.row_height()) as usize)
                });
                if let (Some(index), Ok(owner)) = (choice, GetWindow(window, GW_OWNER)) {
                    with_browser(owner, |browser| {
                        browser.submit_search_suggestion(Some(index))
                    });
                }
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(window, message, wparam, lparam)
    }
}

// The caller uses this only during message dispatch. The popup owns the model
// through DestroyWindow, and the click handler releases its borrow before navigation.
unsafe fn content_for<'a>(window: HWND) -> Option<&'a RefCell<Content>> {
    unsafe { (GetWindowLongPtrW(window, GWLP_USERDATA) as *const RefCell<Content>).as_ref() }
}

fn draw(dc: HDC, area: RECT, content: &Content) {
    let canvas = Canvas {
        dc,
        dpi: content.dpi,
        palette: content.palette,
    };
    let palette = content.palette;
    let s = |value| scale(value, content.dpi);
    canvas.fill(area, palette.border);
    canvas.fill(rect(1, 1, area.right - 1, area.bottom - 1), palette.strip);
    canvas.text(
        "Recent searches",
        rect(s(12), s(2), area.right - s(12), content.header()),
        content.small,
        MUTED,
        false,
    );
    for (index, query) in content.queries.iter().enumerate() {
        let top = content.header() + index as i32 * content.row_height();
        let bottom = top + content.row_height();
        let selected = content.selected == Some(index);
        if selected {
            canvas.rounded(
                rect(s(4), top, area.right - s(4), bottom),
                6,
                palette.hover,
                None,
            );
        }
        canvas.icon(
            rect(s(10), top, s(30), bottom),
            Icon::Search,
            palette.accent,
        );
        canvas.text(
            query,
            rect(s(37), top, area.right - s(12), bottom),
            content.font,
            TEXT,
            false,
        );
    }
}
