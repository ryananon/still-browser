use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::Dialogs::*;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, EM_SETLIMITTEXT, EM_SETMARGINS, EM_SETSEL, ODS_FOCUS, ODS_SELECTED,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Error, PCWSTR, PWSTR, Result, w};

use super::appearance::{Palette, STILL, Wallpaper, rgb, theme_palette};
use super::favicon;
use super::{Command, wide};
use crate::navigation::typed_web_address;
use crate::state::{Appearance, Background, Page, PinnedExtension, Theme};

#[path = "search_popup.rs"]
mod search_popup;
#[path = "userscripts_window.rs"]
pub(super) mod userscripts_window;

pub const ADDRESS_ID: u16 = 101;
pub const SEARCH_ID: u16 = 102;
const ADD_SITE_DIALOG: u16 = 201;
const APPEARANCE_DIALOG: u16 = 202;
const THEME_FIRST_ID: i32 = 2100;
const THEMES: [Theme; 4] = [Theme::Still, Theme::Slate, Theme::Forest, Theme::Plum];
const BACKGROUND_THEME_ID: i32 = 2110;
const BACKGROUND_COLOR_ID: i32 = 2111;
const BACKGROUND_IMAGE_ID: i32 = 2112;
const BACKGROUND_STATUS_ID: i32 = 2113;
const SITE_ADDRESS_ID: i32 = 2011;
const SITE_NAME_ID: i32 = 2012;
const SITE_ERROR_ID: i32 = 2013;
const HOME_ROW_LIMIT: usize = 5;
const RAIL_ROW_LIMIT: usize = 24;

const TEXT: COLORREF = rgb(237, 241, 248);
const MUTED: COLORREF = rgb(164, 178, 200);
const DISABLED: COLORREF = rgb(96, 108, 130);
const INVALID: COLORREF = rgb(247, 169, 162);

pub struct Ui {
    pub hwnd: HWND,
    pub address: HWND,
    pub search: HWND,
    pub dpi: u32,
    font: HFONT,
    small: HFONT,
    title: HFONT,
    home_heading: HFONT,
    brand: HICON,
    appearance: Appearance,
    search_anchors: Cell<[RECT; 2]>,
    search_popup: Option<search_popup::SearchPopup>,
    pub pointer: Option<POINT>,
    pub pressed: Option<Command>,
}

pub struct TabLabel<'a> {
    pub title: &'a str,
    pub sleeping: bool,
    pub loading: bool,
}

pub enum Surface<'a> {
    Start {
        recent: &'a [Page],
        saved: &'a [Page],
    },
    Waiting,
    Error(&'a str),
    Web,
}

pub struct View<'a> {
    pub labels: Vec<TabLabel<'a>>,
    pub active: usize,
    pub back: bool,
    pub forward: bool,
    pub bookmarked: bool,
    pub downloading: bool,
    pub loading: bool,
    pub fullscreen: bool,
    pub bookmarks: &'a [Page],
    pub pinned_extensions: &'a [PinnedExtension],
    pub bookmarks_expanded: bool,
    pub bookmark_offset: usize,
    pub saved_sites_focused: bool,
    pub surface: Surface<'a>,
}

#[derive(Clone, Copy)]
pub struct TabRect {
    pub index: usize,
    pub bounds: RECT,
    pub close: RECT,
}

#[derive(Default)]
struct SiteRow {
    heading: RECT,
    first: RECT,
    step: i32,
    count: usize,
}

#[derive(Default)]
struct BookmarkRail {
    bounds: RECT,
    toggle: RECT,
    saved: RECT,
    add: RECT,
    up: RECT,
    down: RECT,
    rows_top: i32,
    row_height: i32,
    margin: i32,
    start: usize,
    count: usize,
    expanded: bool,
}

impl BookmarkRail {
    fn new(ui: &Ui, bounds: RECT, view: &View<'_>) -> Self {
        if view.fullscreen {
            return Self::default();
        }
        let s = |value| ui.scale(value);
        let margin = s(6);
        let button = |top: i32, height: i32| rect(margin, top, bounds.right - margin, top + height);
        let expanded = view.bookmarks_expanded;
        let toggle = button(bounds.top + s(6), s(34));
        let saved = button(toggle.bottom + s(4), s(34));
        let rows_top = saved.bottom + s(12);
        let row_height = s(36);
        let mut footer = bounds.bottom - margin;
        let mut add = if expanded && footer >= rows_top + s(34) {
            footer -= s(34);
            button(footer, s(34))
        } else {
            RECT::default()
        };
        let mut fit = ((footer - rows_top).max(0) / row_height) as usize;
        let mut up = RECT::default();
        let mut down = RECT::default();
        if view.bookmarks.len() > fit.min(RAIL_ROW_LIMIT) && footer >= rows_top + s(25) {
            footer -= s(25);
            let middle = bounds.right / 2;
            up = rect(margin, footer, middle, footer + s(23));
            down = rect(middle, footer, bounds.right - margin, footer + s(23));
            fit = ((footer - rows_top).max(0) / row_height) as usize;
        }
        let count = view.bookmarks.len().min(fit).min(RAIL_ROW_LIMIT);
        let start = view
            .bookmark_offset
            .min(view.bookmarks.len().saturating_sub(count));
        if add.top < add.bottom && up.top == up.bottom {
            let top = (rows_top + count as i32 * row_height + s(5)).min(add.top);
            add = button(top, s(34));
        }
        Self {
            bounds,
            toggle,
            saved,
            add,
            up,
            down,
            rows_top,
            row_height,
            margin,
            start,
            count,
            expanded,
        }
    }

    fn row(&self, slot: usize) -> RECT {
        let top = self.rows_top + slot as i32 * self.row_height;
        rect(
            self.margin,
            top,
            self.bounds.right - self.margin,
            top + self.row_height,
        )
    }

    fn hit(&self, point: POINT, total: usize) -> Option<Command> {
        [
            (self.toggle, Command::ToggleBookmarkRail, true),
            (self.saved, Command::ShowSavedSites, true),
            (self.add, Command::AddSite, self.expanded),
            (self.up, Command::ScrollBookmarks(-1), self.start > 0),
            (
                self.down,
                Command::ScrollBookmarks(1),
                self.start + self.count < total,
            ),
        ]
        .into_iter()
        .find_map(|(area, command, enabled)| (enabled && contains(area, point)).then_some(command))
        .or_else(|| {
            (0..self.count)
                .find(|&slot| contains(self.row(slot), point))
                .map(|slot| Command::OpenBookmark(self.start + slot))
        })
    }
}

impl SiteRow {
    fn tile(&self, index: usize) -> RECT {
        let x = index as i32 * self.step;
        rect(
            self.first.left + x,
            self.first.top,
            self.first.right + x,
            self.first.bottom,
        )
    }

    fn hit(&self, point: POINT) -> Option<usize> {
        (0..self.count).find(|&index| contains(self.tile(index), point))
    }
}

pub struct Layout {
    pub client: RECT,
    pub content: RECT,
    pub tabs: Vec<TabRect>,
    pub new_tab: RECT,
    pub tab_list: RECT,
    pub toolbar: RECT,
    pub home: RECT,
    pub back: RECT,
    pub forward: RECT,
    pub reload: RECT,
    pub address: RECT,
    pub bookmark: RECT,
    pub downloads: RECT,
    pub extensions: RECT,
    pub pins: [RECT; 8],
    pub pin_count: usize,
    pub menu: RECT,
    pub search: RECT,
    pub search_go: RECT,
    rail: BookmarkRail,
    settings: RECT,
    home_bounds: RECT,
    recent: SiteRow,
    recent_indices: [usize; HOME_ROW_LIMIT],
    saved: SiteRow,
}

impl Layout {
    pub fn bookmark_pages<'a>(&self, bookmarks: &'a [Page]) -> impl Iterator<Item = &'a Page> {
        bookmarks.iter().skip(self.rail.start).take(self.rail.count)
    }

    pub fn rail_contains(&self, point: POINT) -> bool {
        contains(self.rail.bounds, point)
    }

    pub fn scroll_bookmarks(&self, change: i32, total: usize) -> usize {
        self.rail
            .start
            .saturating_add_signed(change as isize)
            .min(total.saturating_sub(self.rail.count))
    }

    pub fn home_pages<'a>(
        &self,
        recent: &'a [Page],
        saved: &'a [Page],
    ) -> impl Iterator<Item = &'a Page> {
        self.recent_indices[..self.recent.count]
            .iter()
            .map(|&index| &recent[index])
            .chain(saved.iter().take(self.saved.count.saturating_sub(1)))
    }

    pub fn hit(&self, view: &View<'_>, point: POINT) -> Option<Command> {
        if view.fullscreen {
            return None;
        }
        if self.rail_contains(point) {
            return self.rail.hit(point, view.bookmarks.len());
        }
        for (bounds, pin) in self.pins[..self.pin_count]
            .iter()
            .zip(view.pinned_extensions)
        {
            if contains(*bounds, point) {
                return Some(Command::Extension(super::extensions::Action::Open {
                    id: pin.id.clone(),
                    popup: true,
                }));
            }
        }
        for tab in &self.tabs {
            if contains(tab.close, point) {
                return Some(Command::Close(tab.index));
            }
            if contains(tab.bounds, point) {
                return Some(Command::Select(tab.index));
            }
        }
        for (area, command, enabled) in [
            (self.new_tab, Command::NewTab, true),
            (
                self.tab_list,
                Command::TabList,
                view.labels.len() > self.tabs.len(),
            ),
            (self.back, Command::Back, view.back),
            (self.forward, Command::Forward, view.forward),
            (self.home, Command::Home, true),
            (
                self.reload,
                Command::Reload,
                view.loading || !matches!(view.surface, Surface::Start { .. }),
            ),
            (
                self.bookmark,
                Command::Bookmark,
                matches!(view.surface, Surface::Web),
            ),
            (self.downloads, Command::Downloads, true),
            (self.extensions, Command::Extensions, true),
            (self.menu, Command::Menu, true),
            (
                self.search_go,
                Command::Submit,
                matches!(view.surface, Surface::Start { .. }),
            ),
            (
                self.settings,
                Command::Settings,
                matches!(view.surface, Surface::Start { .. }),
            ),
        ] {
            if enabled && contains(area, point) {
                return Some(command);
            }
        }
        if contains(self.address, point) {
            return Some(Command::Address);
        }
        if matches!(view.surface, Surface::Start { .. }) {
            if contains(self.search, point) {
                return Some(Command::Search);
            }
            if let Some(index) = self.recent.hit(point) {
                return Some(Command::OpenRecent(self.recent_indices[index]));
            }
            return self.saved.hit(point).map(|index| {
                if index + 1 == self.saved.count {
                    Command::AddSite
                } else {
                    Command::OpenBookmark(index)
                }
            });
        }
        None
    }
}

impl Ui {
    pub fn new(
        hwnd: HWND,
        instance: windows::Win32::Foundation::HINSTANCE,
        dpi: u32,
    ) -> Result<Self> {
        let address = create_edit(hwnd, instance, ADDRESS_ID)?;
        let search = create_edit(hwnd, instance, SEARCH_ID)?;
        // The registered window class owns this icon for the life of the app.
        let brand = HICON(unsafe { GetClassLongPtrW(hwnd, GCLP_HICON) } as *mut _);
        let mut ui = Self {
            hwnd,
            address,
            search,
            dpi,
            font: HFONT::default(),
            small: HFONT::default(),
            title: HFONT::default(),
            home_heading: HFONT::default(),
            brand,
            appearance: Appearance::default(),
            search_anchors: Cell::default(),
            search_popup: None,
            pointer: None,
            pressed: None,
        };
        ui.set_dpi(dpi);
        Ok(ui)
    }

    pub fn scale(&self, value: i32) -> i32 {
        scale(value, self.dpi)
    }

    pub fn apply_appearance(&mut self, appearance: Appearance) {
        self.dismiss_searches();
        self.appearance = appearance;
        let palette = theme_palette(appearance.theme);
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, appearance.theme as isize);
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_CAPTION_COLOR,
                (&raw const palette.strip).cast(),
                size_of::<COLORREF>() as u32,
            );
            for edit in [self.address, self.search] {
                let _ = InvalidateRect(Some(edit), None, true);
            }
        }
        self.invalidate();
    }

    pub fn set_dpi(&mut self, dpi: u32) {
        self.dismiss_searches();
        self.dpi = dpi.max(96);
        let old_fonts = [self.font, self.small, self.title, self.home_heading];
        self.font = make_font(self.scale(15), 400, w!("Segoe UI"));
        self.small = make_font(self.scale(13), 400, w!("Segoe UI"));
        self.title = make_font(self.scale(32), 600, w!("Segoe UI Variable Display"));
        self.home_heading = make_font(self.scale(18), 650, w!("Segoe UI"));
        for edit in [self.address, self.search] {
            unsafe {
                SendMessageW(
                    edit,
                    WM_SETFONT,
                    Some(WPARAM(self.font.0 as usize)),
                    Some(LPARAM(1)),
                )
            };
        }
        for font in old_fonts {
            if !font.0.is_null() {
                unsafe {
                    let _ = DeleteObject(font.into());
                }
            }
        }
    }

    pub fn layout(&self, view: &View<'_>) -> Layout {
        let s = |value| self.scale(value);
        let mut client = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut client);
        }
        let width = client.right;
        let height = client.bottom;
        let strip_height = s(47);
        let chrome_height = s(101);
        let mut tabs = Vec::new();
        let tabs_start = s(47);
        let overflow = view.labels.len().saturating_mul(s(108) as usize)
            > width.saturating_sub(tabs_start + s(50)).max(0) as usize;
        let available = width
            .saturating_sub(tabs_start + s(if overflow { 92 } else { 50 }))
            .max(s(108));
        let visible = (available / s(108)).max(1) as usize;
        let count = view.labels.len().min(visible).max(1);
        let first = view
            .active
            .saturating_sub(count / 2)
            .min(view.labels.len().saturating_sub(count));
        let tab_width = (available / count as i32).min(s(223));
        let mut x = tabs_start;
        for index in first..view.labels.len().min(first + count) {
            tabs.push(TabRect {
                index,
                bounds: rect(x, s(6), x + tab_width - s(4), s(43)),
                close: rect(x + tab_width - s(34), s(12), x + tab_width - s(8), s(37)),
            });
            x += tab_width;
        }

        let toolbar_button = |x: i32| rect(x, s(56), x + s(34), s(92));
        let mut pins = [RECT::default(); 8];
        let pin_count = view
            .pinned_extensions
            .len()
            .min(pins.len())
            .min(((width - s(470)).max(0) / s(38)) as usize);
        let address_right = width - s(133) - pin_count as i32 * s(38);
        for (index, bounds) in pins[..pin_count].iter_mut().enumerate() {
            *bounds = toolbar_button(address_right + s(6) + index as i32 * s(38));
        }
        let margin = s(24);
        let content_top = if view.fullscreen { 0 } else { chrome_height };
        let content_left = if view.fullscreen {
            0
        } else if view.bookmarks_expanded {
            s(190).min(width / 3).max(s(48))
        } else {
            s(48)
        };
        let content_width = (width - content_left).max(0);
        let panel_width = (content_width - 2 * margin).clamp(1, s(760));
        let panel_left = content_left + (content_width - panel_width) / 2;
        let field_width = panel_width.min(s(552));
        let content_height = (height - content_top).max(0);
        let compact = content_height < s(440);
        let hero_top = content_top + ((content_height - s(340)) / 4).clamp(s(20), s(86));
        let search_top = hero_top + s(if compact { 48 } else { 60 });
        let search = rect(
            content_left + (content_width - field_width) / 2,
            search_top,
            content_left + (content_width + field_width) / 2,
            search_top + s(55),
        );
        let mut recent_indices = [0; HOME_ROW_LIMIT];
        let (recent, saved, home_bounds) = match view.surface {
            Surface::Start { recent, saved } => {
                let gap = s(12);
                let columns = (((panel_width + gap) / s(123)).max(1) as usize).min(HOME_ROW_LIMIT);
                let tile_width = (panel_width - gap * (columns as i32 - 1)) / columns as i32;
                let row = |top, count| {
                    let tile_top = top + s(if compact { 31 } else { 37 });
                    SiteRow {
                        heading: rect(panel_left, top, panel_left + panel_width, top + s(25)),
                        first: rect(
                            panel_left,
                            tile_top,
                            panel_left + tile_width,
                            tile_top + s(if compact { 45 } else { 53 }),
                        ),
                        step: tile_width + gap,
                        count,
                    }
                };
                let recent_top = search.bottom + s(if compact { 23 } else { 42 });
                let count = recent_shortcuts(recent, &mut recent_indices[..columns]);
                let saved = row(
                    recent_top + s(if compact { 91 } else { 115 }),
                    (saved.len() + 1).min(columns),
                );
                let bottom = saved.first.bottom;
                (
                    row(recent_top, count),
                    saved,
                    rect(panel_left, hero_top, panel_left + panel_width, bottom),
                )
            }
            _ => (SiteRow::default(), SiteRow::default(), RECT::default()),
        };

        Layout {
            client,
            content: rect(content_left, content_top, width, height.max(content_top)),
            tabs,
            new_tab: rect(x + s(1), s(7), x + s(36), s(42)),
            tab_list: rect(width - s(43), s(7), width - s(9), s(42)),
            toolbar: rect(0, strip_height, width, chrome_height),
            home: toolbar_button(s(10)),
            back: toolbar_button(s(48)),
            forward: toolbar_button(s(86)),
            reload: toolbar_button(s(124)),
            address: rect(s(167), s(56), address_right, s(92)),
            bookmark: toolbar_button(address_right - s(37)),
            downloads: toolbar_button(width - s(127)),
            extensions: toolbar_button(width - s(85)),
            pins,
            pin_count,
            menu: toolbar_button(width - s(43)),
            search,
            search_go: rect(
                search.right - s(46),
                search.top + s(9),
                search.right - s(9),
                search.bottom - s(9),
            ),
            rail: BookmarkRail::new(
                self,
                rect(0, content_top, content_left, height.max(content_top)),
                view,
            ),
            settings: rect(
                width - s(56),
                content_top + s(12),
                width - s(18),
                content_top + s(50),
            ),
            home_bounds,
            recent,
            recent_indices,
            saved,
        }
    }

    pub fn position_inputs(&self, layout: &Layout, view: &View<'_>) {
        let s = |value| self.scale(value);
        let show_home = !view.fullscreen && matches!(view.surface, Surface::Start { .. });
        let row = layout.address;
        let search = layout.search;
        self.search_anchors.set([
            if view.fullscreen {
                RECT::default()
            } else {
                row
            },
            if show_home { search } else { RECT::default() },
        ]);
        unsafe {
            let _ = ShowWindow(
                self.address,
                if view.fullscreen { SW_HIDE } else { SW_SHOWNA },
            );
            let _ = ShowWindow(self.search, if show_home { SW_SHOWNA } else { SW_HIDE });
            let _ = SetWindowPos(
                self.address,
                None,
                row.left + s(34),
                row.top + s(8),
                (row.right - row.left - s(72)).max(1),
                s(21),
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            if show_home {
                let _ = SetWindowPos(
                    self.search,
                    None,
                    search.left + s(45),
                    search.top + s(17),
                    (search.right - search.left - s(96)).max(1),
                    s(21),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }

    pub fn invalidate(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    pub fn invalidate_rail(&self, layout: &Layout) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), Some(&layout.rail.bounds), false);
        }
    }

    pub fn set_edit(&self, field: HWND, value: &str) {
        if edit_text(field) != value {
            let value = wide(value);
            unsafe {
                let _ = SetWindowTextW(field, PCWSTR(value.as_ptr()));
            }
        }
    }

    pub fn focus(&self, field: HWND, select: bool) {
        unsafe {
            let _ = SetFocus(Some(field));
            if select {
                SendMessageW(field, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
            }
        }
        self.invalidate();
    }

    pub fn show_searches(&mut self, field: HWND, queries: Vec<String>) {
        let anchor = self.search_anchors.get()[usize::from(field == self.search)];
        let mut popup = self.search_popup.take();
        search_popup::SearchPopup::show(&mut popup, self, anchor, queries);
        self.search_popup = popup;
    }

    pub fn dismiss_searches(&mut self) -> bool {
        self.search_popup.take().is_some()
    }

    pub fn move_search_choice(&self, down: bool) -> bool {
        if let Some(popup) = &self.search_popup {
            popup.move_selection(down);
            return true;
        }
        false
    }

    pub fn search_choice(&self, index: Option<usize>) -> Option<String> {
        self.search_popup.as_ref()?.choice(index)
    }

    pub fn paint(
        &self,
        view: &View<'_>,
        icons: &favicon::Cache,
        extension_icons: &BTreeMap<String, favicon::Pixels>,
        wallpaper: Option<&Wallpaper>,
    ) {
        let layout = self.layout(view);
        let hover = self.pointer.and_then(|point| layout.hit(view, point));
        let over_rail = self
            .pointer
            .is_some_and(|point| layout.rail_contains(point));
        let palette = theme_palette(self.appearance.theme);
        let home_color = palette.backdrop(self.appearance.background);
        let wallpaper = wallpaper.filter(|_| self.appearance.background == Background::Image);
        let mut paint = PAINTSTRUCT::default();
        unsafe {
            let destination = BeginPaint(self.hwnd, &mut paint);
            let damage = paint.rcPaint;
            if view.fullscreen {
                self.paint_region(destination, damage, layout.content, |_| {});
                let _ = EndPaint(self.hwnd, &paint);
                return;
            }
            self.paint_region(
                destination,
                damage,
                rect(0, 0, layout.client.right, layout.content.top),
                |canvas| self.draw_chrome(canvas, &layout, view, extension_icons, hover.clone()),
            );
            self.paint_region(destination, damage, layout.rail.bounds, |canvas| {
                self.draw_bookmark_rail(
                    canvas,
                    &layout,
                    view.bookmarks,
                    icons,
                    hover.as_ref().filter(|_| over_rail),
                );
            });
            let hover = hover.filter(|_| !over_rail);
            if matches!(view.surface, Surface::Start { .. }) {
                let backdrop = Canvas {
                    dc: destination,
                    dpi: self.dpi,
                    palette,
                };
                let home = layout.home_bounds;
                let content = layout.content;
                if let Some(image) = wallpaper {
                    let saved = SaveDC(destination);
                    if saved != 0 {
                        for bounds in [home, layout.settings] {
                            ExcludeClipRect(
                                destination,
                                bounds.left,
                                bounds.top,
                                bounds.right,
                                bounds.bottom,
                            );
                        }
                        backdrop.wallpaper(layout.content, image);
                        let _ = RestoreDC(destination, saved);
                    } else {
                        backdrop.wallpaper(layout.content, image);
                    }
                } else {
                    // Keep the unadorned margins outside the scratch bitmap.
                    for area in [
                        rect(content.left, content.top, content.right, home.top),
                        rect(content.left, home.top, home.left, home.bottom),
                        rect(home.right, home.top, content.right, home.bottom),
                        rect(content.left, home.bottom, content.right, content.bottom),
                    ] {
                        backdrop.fill(area, home_color);
                    }
                }
                self.paint_region(destination, damage, home, |canvas| {
                    if let Some(image) = wallpaper {
                        canvas.wallpaper(layout.content, image);
                    } else {
                        canvas.fill(home, home_color);
                    }
                    self.draw_surface(canvas, &layout, view, icons, hover);
                });
                self.paint_region(destination, damage, layout.settings, |canvas| {
                    if let Some(image) = wallpaper {
                        canvas.wallpaper(layout.content, image);
                    } else {
                        canvas.fill(layout.settings, home_color);
                    }
                    let hot = self
                        .pointer
                        .is_some_and(|point| contains(layout.settings, point));
                    canvas.rounded(
                        layout.settings,
                        15,
                        if hot { palette.hover } else { palette.field },
                        Some(palette.border),
                    );
                    canvas.icon(
                        layout.settings,
                        Icon::Settings,
                        if hot { palette.accent } else { TEXT },
                    );
                });
            } else {
                self.paint_region(destination, damage, layout.content, |canvas| {
                    self.draw_surface(canvas, &layout, view, icons, hover);
                });
            }
            let _ = EndPaint(self.hwnd, &paint);
        }
    }

    fn draw_bookmark_rail(
        &self,
        canvas: &Canvas,
        layout: &Layout,
        pages: &[Page],
        icons: &favicon::Cache,
        hover: Option<&Command>,
    ) {
        let rail = &layout.rail;
        let s = |value| self.scale(value);
        let palette = canvas.palette;
        canvas.fill(rail.bounds, palette.strip);
        canvas.fill(
            rect(
                rail.bounds.right - s(1),
                rail.bounds.top,
                rail.bounds.right,
                rail.bounds.bottom,
            ),
            palette.border,
        );
        let icon_bounds = |bounds: RECT| {
            if rail.expanded {
                rect(
                    bounds.left + s(5),
                    bounds.top,
                    bounds.left + s(29),
                    bounds.bottom,
                )
            } else {
                bounds
            }
        };
        let label = |bounds: RECT, text: &str, color| {
            canvas.text(
                text,
                rect(
                    bounds.left + s(35),
                    bounds.top,
                    bounds.right - s(6),
                    bounds.bottom,
                ),
                self.small,
                color,
                false,
            );
        };
        let row_background = |bounds: RECT, active: bool| {
            if active {
                canvas.rounded(bounds, 11, palette.hover, None);
                palette.hover
            } else {
                palette.strip
            }
        };
        let toggle = hover == Some(&Command::ToggleBookmarkRail);
        row_background(rail.toggle, toggle);
        canvas.icon(
            icon_bounds(rail.toggle),
            if rail.expanded {
                Icon::CollapseRail
            } else {
                Icon::ExpandRail
            },
            if toggle { palette.accent } else { MUTED },
        );
        if rail.expanded {
            label(rail.toggle, "Bookmarks", TEXT);
        }
        let saved = hover == Some(&Command::ShowSavedSites);
        row_background(rail.saved, saved);
        canvas.icon(icon_bounds(rail.saved), Icon::StarOn, palette.accent);
        if rail.expanded {
            label(rail.saved, "Saved sites", TEXT);
        }
        canvas.fill(
            rect(
                rail.margin + s(3),
                rail.rows_top - s(6),
                rail.bounds.right - rail.margin - s(3),
                rail.rows_top - s(5),
            ),
            palette.border,
        );
        for (slot, page) in pages.iter().skip(rail.start).take(rail.count).enumerate() {
            let bounds = rail.row(slot);
            let active = hover == Some(&Command::OpenBookmark(rail.start + slot));
            let background = row_background(bounds, active);
            canvas.site_icon(
                self,
                icon_bounds(bounds),
                page,
                page.label(),
                icons,
                background,
            );
            if rail.expanded {
                label(bounds, page.label(), TEXT);
            }
        }
        for (bounds, icon, change, enabled) in [
            (rail.up, Icon::ChevronUp, -1, rail.start > 0),
            (
                rail.down,
                Icon::Chevron,
                1,
                rail.start + rail.count < pages.len(),
            ),
        ] {
            if bounds.top < bounds.bottom {
                canvas.button(
                    bounds,
                    icon,
                    enabled,
                    hover == Some(&Command::ScrollBookmarks(change)),
                );
            }
        }
        if rail.expanded && rail.add.top < rail.add.bottom {
            row_background(rail.add, hover == Some(&Command::AddSite));
            canvas.icon(icon_bounds(rail.add), Icon::Plus, palette.accent);
            label(rail.add, "Add site", palette.accent);
        }
    }

    fn paint_region(
        &self,
        destination: HDC,
        damage: RECT,
        region: RECT,
        draw: impl FnOnce(&Canvas),
    ) {
        let area = rect(
            damage.left.max(region.left),
            damage.top.max(region.top),
            damage.right.min(region.right),
            damage.bottom.min(region.bottom),
        );
        let width = area.right - area.left;
        let height = area.bottom - area.top;
        if width <= 0 || height <= 0 {
            return;
        }
        unsafe {
            let buffer = CreateCompatibleDC(Some(destination));
            let bitmap = CreateCompatibleBitmap(destination, width, height);
            let buffered = !buffer.0.is_null() && !bitmap.0.is_null();
            let old = if buffered {
                let old = SelectObject(buffer, bitmap.into());
                let _ = SetViewportOrgEx(buffer, -area.left, -area.top, None);
                old
            } else {
                HGDIOBJ::default()
            };
            let canvas = Canvas {
                dc: if buffered { buffer } else { destination },
                dpi: self.dpi,
                palette: theme_palette(self.appearance.theme),
            };
            canvas.fill(area, canvas.palette.base);
            draw(&canvas);
            if buffered {
                let _ = BitBlt(
                    destination,
                    area.left,
                    area.top,
                    width,
                    height,
                    Some(buffer),
                    area.left,
                    area.top,
                    SRCCOPY,
                );
                SelectObject(buffer, old);
            }
            if !bitmap.0.is_null() {
                let _ = DeleteObject(bitmap.into());
            }
            if !buffer.0.is_null() {
                let _ = DeleteDC(buffer);
            }
        }
    }

    fn draw_chrome(
        &self,
        canvas: &Canvas,
        layout: &Layout,
        view: &View<'_>,
        extension_icons: &BTreeMap<String, favicon::Pixels>,
        hover: Option<Command>,
    ) {
        let s = |value| self.scale(value);
        canvas.fill(
            rect(0, 0, layout.client.right, layout.toolbar.top),
            canvas.palette.strip,
        );
        canvas.brand(self.brand, s(24), s(24), s(27));
        for tab in &layout.tabs {
            let label = &view.labels[tab.index];
            let active = tab.index == view.active;
            if active
                || matches!(hover, Some(Command::Select(index) | Command::Close(index)) if index == tab.index)
            {
                canvas.rounded(
                    tab.bounds,
                    9,
                    if active {
                        canvas.palette.field
                    } else {
                        canvas.palette.toolbar
                    },
                    None,
                );
            }
            if active {
                canvas.rounded(
                    rect(
                        tab.bounds.left + s(12),
                        tab.bounds.top,
                        tab.bounds.right - s(12),
                        tab.bounds.top + s(2),
                    ),
                    2,
                    canvas.palette.accent,
                    None,
                );
            }
            let icon = rect(
                tab.bounds.left + s(8),
                tab.bounds.top + s(8),
                tab.bounds.left + s(29),
                tab.bounds.bottom - s(8),
            );
            canvas.icon(
                icon,
                if label.sleeping {
                    Icon::Moon
                } else if label.loading {
                    Icon::Loading
                } else {
                    Icon::Page
                },
                if label.loading || active {
                    canvas.palette.accent
                } else {
                    MUTED
                },
            );
            canvas.text(
                label.title,
                rect(
                    tab.bounds.left + s(33),
                    tab.bounds.top,
                    tab.close.left - s(3),
                    tab.bounds.bottom,
                ),
                self.small,
                if active { TEXT } else { MUTED },
                false,
            );
            let close_hover = hover == Some(Command::Close(tab.index));
            if close_hover {
                canvas.rounded(tab.close, 6, canvas.palette.hover, None);
            }
            if active || close_hover || hover == Some(Command::Select(tab.index)) {
                canvas.icon(tab.close, Icon::Close, MUTED);
            }
        }
        canvas.button(
            layout.new_tab,
            Icon::Plus,
            true,
            hover == Some(Command::NewTab),
        );
        if layout.tabs.len() != view.labels.len() {
            canvas.button(
                layout.tab_list,
                Icon::Chevron,
                true,
                hover == Some(Command::TabList),
            );
        }

        canvas.fill(layout.toolbar, canvas.palette.toolbar);
        canvas.fill(
            rect(
                0,
                layout.toolbar.bottom - s(1),
                layout.toolbar.right,
                layout.toolbar.bottom,
            ),
            canvas.palette.border,
        );
        canvas.button(layout.home, Icon::Home, true, hover == Some(Command::Home));
        canvas.button(
            layout.back,
            Icon::Back,
            view.back,
            hover == Some(Command::Back),
        );
        canvas.button(
            layout.forward,
            Icon::Forward,
            view.forward,
            hover == Some(Command::Forward),
        );
        canvas.button(
            layout.reload,
            if view.loading {
                Icon::Close
            } else {
                Icon::Reload
            },
            view.loading || !matches!(view.surface, Surface::Start { .. }),
            hover == Some(Command::Reload),
        );
        let focus = unsafe { GetFocus() };
        canvas.rounded(
            layout.address,
            11,
            canvas.palette.field,
            Some(if focus == self.address {
                canvas.palette.accent
            } else {
                canvas.palette.border
            }),
        );
        canvas.icon(
            rect(
                layout.address.left,
                layout.address.top,
                layout.address.left + s(36),
                layout.address.bottom,
            ),
            Icon::Globe,
            MUTED,
        );
        canvas.button(
            layout.bookmark,
            if view.bookmarked {
                Icon::StarOn
            } else {
                Icon::Star
            },
            matches!(view.surface, Surface::Web),
            hover == Some(Command::Bookmark),
        );
        canvas.button(
            layout.downloads,
            Icon::Download,
            true,
            hover == Some(Command::Downloads),
        );
        if view.downloading {
            let right = layout.downloads.right - s(4);
            let top = layout.downloads.top + s(4);
            canvas.rounded(
                rect(right - s(5), top, right, top + s(5)),
                4,
                canvas.palette.accent,
                None,
            );
        }
        canvas.button(layout.menu, Icon::Menu, true, hover == Some(Command::Menu));
        canvas.button(
            layout.extensions,
            Icon::Extensions,
            true,
            hover == Some(Command::Extensions),
        );
        for (&bounds, pin) in layout.pins[..layout.pin_count]
            .iter()
            .zip(view.pinned_extensions)
        {
            let hovered = matches!(&hover, Some(Command::Extension(super::extensions::Action::Open { id, .. })) if *id == pin.id);
            if hovered {
                canvas.rounded(bounds, 9, canvas.palette.hover, None);
            }
            if let Some(pixels) = extension_icons.get(&pin.id) {
                let x = (bounds.left + bounds.right) / 2;
                let y = (bounds.top + bounds.bottom) / 2;
                canvas.favicon(
                    rect(x - s(10), y - s(10), x + s(10), y + s(10)),
                    if hovered {
                        canvas.palette.hover
                    } else {
                        canvas.palette.toolbar
                    },
                    pixels,
                );
                continue;
            }
            let mut letter = [0; 4];
            let label = pin
                .name
                .chars()
                .find(|c| c.is_alphanumeric())
                .unwrap_or('•');
            canvas.text(
                label.encode_utf8(&mut letter),
                bounds,
                self.font,
                canvas.palette.accent,
                true,
            );
        }

        if view.loading {
            canvas.fill(
                rect(
                    0,
                    layout.toolbar.bottom - s(2),
                    layout.toolbar.right,
                    layout.toolbar.bottom,
                ),
                canvas.palette.accent,
            );
        }
    }

    fn draw_surface(
        &self,
        canvas: &Canvas,
        layout: &Layout,
        view: &View<'_>,
        icons: &favicon::Cache,
        hover: Option<Command>,
    ) {
        let s = |value| self.scale(value);
        let focus = unsafe { GetFocus() };
        match view.surface {
            Surface::Start { recent, saved } => {
                let home_text = readable_ink(canvas.palette.backdrop(self.appearance.background));
                let saved_focused = view.saved_sites_focused && focus == self.hwnd;
                canvas.text(
                    "Recently visited",
                    layout.recent.heading,
                    self.home_heading,
                    home_text,
                    false,
                );
                if layout.recent.count == 0 {
                    canvas.text(
                        "Your recent sites will appear here",
                        rect(
                            layout.recent.heading.left,
                            layout.recent.first.top,
                            layout.recent.heading.right,
                            layout.recent.first.bottom,
                        ),
                        self.small,
                        if home_text == TEXT { MUTED } else { home_text },
                        false,
                    );
                }
                for (slot, &index) in layout.recent_indices[..layout.recent.count]
                    .iter()
                    .enumerate()
                {
                    let page = &recent[index];
                    canvas.site_tile(
                        self,
                        layout.recent.tile(slot),
                        Some((page, recent_label(page))),
                        icons,
                        hover == Some(Command::OpenRecent(index)),
                    );
                }
                canvas.text(
                    "Saved sites",
                    layout.saved.heading,
                    self.home_heading,
                    home_text,
                    false,
                );
                let add = layout.saved.count - 1;
                for (index, page) in saved[..add].iter().enumerate() {
                    canvas.site_tile(
                        self,
                        layout.saved.tile(index),
                        Some((page, page.label())),
                        icons,
                        hover == Some(Command::OpenBookmark(index))
                            || (saved_focused && index == 0),
                    );
                }
                canvas.site_tile(
                    self,
                    layout.saved.tile(add),
                    None,
                    icons,
                    hover == Some(Command::AddSite) || (saved_focused && add == 0),
                );

                let start = layout.search;
                let center = (start.left + start.right) / 2;
                canvas.brand(self.brand, center - s(26), start.top - s(26), s(28));
                canvas.text(
                    "Still",
                    rect(
                        center - s(6),
                        start.top - s(47),
                        center + s(59),
                        start.top - s(7),
                    ),
                    self.title,
                    home_text,
                    false,
                );
                canvas.rounded(
                    start,
                    13,
                    canvas.palette.field,
                    Some(if focus == self.search {
                        canvas.palette.accent
                    } else {
                        canvas.palette.border
                    }),
                );
                canvas.icon(
                    rect(
                        start.left + s(6),
                        start.top,
                        start.left + s(45),
                        start.bottom,
                    ),
                    Icon::Search,
                    canvas.palette.accent,
                );
                canvas.rounded(
                    layout.search_go,
                    7,
                    if hover == Some(Command::Submit) {
                        canvas.palette.hover
                    } else {
                        canvas.palette.toolbar
                    },
                    None,
                );
                canvas.icon(layout.search_go, Icon::Enter, MUTED);
            }
            Surface::Waiting => {
                canvas.text("Opening page…", layout.content, self.font, MUTED, true)
            }
            Surface::Error(message) => canvas.text(message, layout.content, self.font, TEXT, true),
            Surface::Web => {}
        }
    }
}

impl Drop for Ui {
    fn drop(&mut self) {
        self.dismiss_searches();
        unsafe {
            for font in [self.font, self.small, self.title, self.home_heading] {
                let _ = DeleteObject(font.into());
            }
        }
    }
}

pub fn window_palette(hwnd: HWND) -> &'static Palette {
    let index = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as usize;
    theme_palette(THEMES.get(index).copied().unwrap_or_default())
}

fn owner_palette(dialog: HWND) -> &'static Palette {
    unsafe { GetWindow(dialog, GW_OWNER) }.map_or(&STILL, |owner| {
        window_palette(unsafe { GetAncestor(owner, GA_ROOTOWNER) })
    })
}

fn readable_ink(color: COLORREF) -> COLORREF {
    let [r, g, b, _] = color.0.to_le_bytes();
    if 299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b) >= 142_000 {
        STILL.base
    } else {
        TEXT
    }
}

struct AppearanceDraft {
    value: Appearance,
    wallpaper: Option<Wallpaper>,
    invalid_image: bool,
}

pub fn appearance_dialog(
    owner: HWND,
    current: Appearance,
) -> Result<Option<(Appearance, Option<Wallpaper>)>> {
    let instance = HINSTANCE(unsafe { GetModuleHandleW(None)? }.0);
    // The dialog and its nested pickers can repaint while a Windows API is running.
    let draft = RefCell::new(AppearanceDraft {
        value: current,
        wallpaper: None,
        invalid_image: false,
    });
    let status = unsafe {
        DialogBoxParamW(
            Some(instance),
            PCWSTR(usize::from(APPEARANCE_DIALOG) as *const u16),
            Some(owner),
            Some(appearance_proc),
            LPARAM(&raw const draft as isize),
        )
    };
    if status == -1 {
        Err(Error::from_thread())
    } else {
        let draft = draft.into_inner();
        Ok((status == IDOK.0 as isize).then_some((draft.value, draft.wallpaper)))
    }
}

unsafe extern "system" fn appearance_proc(
    dialog: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> isize {
    unsafe {
        if message == WM_INITDIALOG {
            SetWindowLongPtrW(dialog, GWLP_USERDATA, lparam.0);
            dark_titlebar(dialog);
            SendMessageW(dialog, DM_SETDEFID, Some(WPARAM(IDOK.0 as usize)), None);
        }
        // DialogBoxParamW keeps this dialog and its borrowed state scoped to the call.
        let draft = GetWindowLongPtrW(dialog, GWLP_USERDATA) as *const RefCell<AppearanceDraft>;
        let Some(draft) = draft.as_ref() else {
            return 0;
        };
        let current = draft.borrow().value;
        let palette = theme_palette(current.theme);
        match message {
            WM_INITDIALOG => update_appearance_dialog(dialog, &draft.borrow()),
            WM_ERASEBKGND => return 1,
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(dialog, &mut paint);
                let canvas = Canvas {
                    dc,
                    dpi: GetDpiForWindow(dialog).max(96),
                    palette,
                };
                canvas.fill(paint.rcPaint, palette.base);
                let _ = EndPaint(dialog, &paint);
            }
            WM_CTLCOLORSTATIC => {
                let dc = HDC(wparam.0 as *mut _);
                let is_status = GetDlgCtrlID(HWND(lparam.0 as *mut _)) == BACKGROUND_STATUS_ID;
                let ink = if is_status {
                    if draft.borrow().invalid_image {
                        INVALID
                    } else {
                        MUTED
                    }
                } else {
                    TEXT
                };
                return color_brush(dc, ink, palette.base);
            }
            WM_DRAWITEM => {
                let item = &*(lparam.0 as *const DRAWITEMSTRUCT);
                let id = item.CtlID as i32;
                if id == IDOK.0 || id == IDCANCEL.0 {
                    draw_dialog_button(dialog, item, palette, "Apply");
                } else {
                    draw_appearance_choice(dialog, item, current, palette);
                }
            }
            WM_COMMAND => {
                let id = wparam.0 as u16 as i32;
                if id == IDOK.0 || id == IDCANCEL.0 {
                    let _ = EndDialog(dialog, id as isize);
                    return 1;
                }
                if let Some(theme) = theme_for_button(id) {
                    draft.borrow_mut().value.theme = theme;
                } else {
                    match id {
                        BACKGROUND_THEME_ID => {
                            let mut state = draft.borrow_mut();
                            state.value.background = Background::Theme;
                            state.wallpaper = None;
                            state.invalid_image = false;
                        }
                        BACKGROUND_COLOR_ID => {
                            if let Some(color) =
                                pick_color(dialog, palette.backdrop(current.background))
                            {
                                let mut state = draft.borrow_mut();
                                state.value.background = Background::Solid(color.0);
                                state.wallpaper = None;
                                state.invalid_image = false;
                            }
                        }
                        BACKGROUND_IMAGE_ID => {
                            if let Some(path) = pick_wallpaper(dialog) {
                                let image = Wallpaper::import(&path);
                                let mut state = draft.borrow_mut();
                                match image {
                                    Ok(image) => {
                                        state.value.background = Background::Image;
                                        state.wallpaper = Some(image);
                                        state.invalid_image = false;
                                    }
                                    Err(_) => state.invalid_image = true,
                                }
                            }
                        }
                        _ => return 0,
                    }
                }
                update_appearance_dialog(dialog, &draft.borrow());
            }
            _ => return 0,
        }
    }
    1
}

fn theme_for_button(id: i32) -> Option<Theme> {
    THEMES
        .get(id.checked_sub(THEME_FIRST_ID)? as usize)
        .copied()
}

fn update_appearance_dialog(dialog: HWND, draft: &AppearanceDraft) {
    let status = if draft.invalid_image {
        w!("Choose a PNG, JPG or BMP under 24 MB and 24 megapixels.")
    } else {
        match draft.value.background {
            Background::Theme => w!("Home follows the browser color."),
            Background::Solid(_) => w!("Home uses your selected solid color."),
            Background::Image if draft.wallpaper.is_some() => w!("Image ready to apply."),
            Background::Image => w!("Home uses your saved image."),
        }
    };
    unsafe {
        let _ = SetDlgItemTextW(dialog, BACKGROUND_STATUS_ID, status);
        let _ = RedrawWindow(Some(dialog), None, None, RDW_INVALIDATE | RDW_ALLCHILDREN);
    }
}

fn draw_appearance_choice(
    dialog: HWND,
    item: &DRAWITEMSTRUCT,
    current: Appearance,
    palette: &'static Palette,
) {
    let id = item.CtlID as i32;
    let theme = theme_for_button(id);
    let selected = theme.map_or_else(
        || {
            matches!(
                (id, current.background),
                (BACKGROUND_THEME_ID, Background::Theme)
                    | (BACKGROUND_COLOR_ID, Background::Solid(_))
                    | (BACKGROUND_IMAGE_ID, Background::Image)
            )
        },
        |theme| theme == current.theme,
    );
    let canvas = Canvas {
        dc: item.hDC,
        dpi: unsafe { GetDpiForWindow(dialog) }.max(96),
        palette,
    };
    let focused = item.itemState.0 & ODS_FOCUS.0 != 0;
    let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
    canvas.fill(item.rcItem, palette.base);
    canvas.rounded(
        item.rcItem,
        12,
        if pressed || selected {
            palette.hover
        } else {
            palette.field
        },
        Some(if focused || selected {
            palette.accent
        } else {
            palette.border
        }),
    );
    let mut label_area = item.rcItem;
    if let Some(theme) = theme {
        let x = label_area.left + scale(11, canvas.dpi);
        let y = (label_area.top + label_area.bottom - scale(10, canvas.dpi)) / 2;
        let size = scale(10, canvas.dpi);
        canvas.rounded(
            rect(x, y, x + size, y + size),
            10,
            theme_palette(theme).accent,
            None,
        );
        label_area.left += scale(18, canvas.dpi);
    }
    let font = HFONT(unsafe { SendMessageW(dialog, WM_GETFONT, None, None) }.0 as *mut _);
    canvas.text(&edit_text(item.hwndItem), label_area, font, TEXT, true);
}

fn pick_color(dialog: HWND, initial: COLORREF) -> Option<COLORREF> {
    let mut swatches = [COLORREF(0x00ff_ffff); 16];
    let mut picker = CHOOSECOLORW {
        lStructSize: size_of::<CHOOSECOLORW>() as u32,
        hwndOwner: dialog,
        rgbResult: initial,
        lpCustColors: swatches.as_mut_ptr(),
        Flags: CC_RGBINIT | CC_FULLOPEN,
        ..Default::default()
    };
    unsafe { ChooseColorW(&mut picker) }
        .as_bool()
        .then_some(picker.rgbResult)
}

fn pick_wallpaper(dialog: HWND) -> Option<PathBuf> {
    let mut path = vec![0u16; 32_768];
    let mut picker = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: dialog,
        lpstrFilter: w!("Images (*.png;*.jpg;*.bmp)\0*.png;*.jpg;*.jpeg;*.bmp\0"),
        lpstrFile: PWSTR(path.as_mut_ptr()),
        nMaxFile: path.len() as u32,
        lpstrTitle: w!("Choose a home background"),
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

pub fn add_site(owner: HWND) -> Result<Option<Page>> {
    let instance = HINSTANCE(unsafe { GetModuleHandleW(None)? }.0);
    let mut page: Option<Page> = None;
    let status = unsafe {
        DialogBoxParamW(
            Some(instance),
            PCWSTR(usize::from(ADD_SITE_DIALOG) as *const u16),
            Some(owner),
            Some(add_site_proc),
            LPARAM(&mut page as *mut Option<Page> as isize),
        )
    };
    if status == -1 {
        Err(Error::from_thread())
    } else {
        Ok(page)
    }
}

pub fn extension_dialog(owner: HWND, review: Option<String>) -> Result<Option<String>> {
    let prompt = match review {
        Some(text) => TextPrompt {
            text,
            review: Some(("Review extension permissions", "Install")),
        },
        None => TextPrompt {
            text: String::new(),
            review: None,
        },
    };
    text_prompt(owner, prompt)
}

fn review_userscript(owner: HWND, text: &str) -> Result<bool> {
    let prompt = TextPrompt {
        text: format!(
            "Enable this userscript?\r\n\r\n{}",
            text.replace('\n', "\r\n")
        ),
        review: Some(("Review userscript access", "Enable")),
    };
    Ok(text_prompt(owner, prompt)?.is_some())
}

struct TextPrompt {
    text: String,
    review: Option<(&'static str, &'static str)>,
}

fn text_prompt(owner: HWND, mut state: TextPrompt) -> Result<Option<String>> {
    let instance = HINSTANCE(unsafe { GetModuleHandleW(None)? }.0);
    let resource = if state.review.is_some() { 205 } else { 204 };
    let status = unsafe {
        DialogBoxParamW(
            Some(instance),
            PCWSTR(resource as *const u16),
            Some(owner),
            Some(text_prompt_proc),
            LPARAM(&raw mut state as isize),
        )
    };
    if status == -1 {
        Err(Error::from_thread())
    } else {
        Ok((status == IDOK.0 as isize).then_some(state.text))
    }
}

unsafe extern "system" fn text_prompt_proc(
    dialog: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> isize {
    const FIELD: i32 = 2300;
    unsafe {
        match message {
            WM_INITDIALOG => {
                dark_titlebar(dialog);
                SetWindowLongPtrW(dialog, GWLP_USERDATA, lparam.0);
                let prompt = &*(lparam.0 as *const TextPrompt);
                let _ = SetDlgItemTextW(dialog, FIELD, PCWSTR(wide(&prompt.text).as_ptr()));
                if let Some((title, _)) = prompt.review {
                    let _ = SetWindowTextW(dialog, PCWSTR(wide(title).as_ptr()));
                    SendMessageW(dialog, DM_SETDEFID, Some(WPARAM(IDCANCEL.0 as usize)), None);
                    if let Ok(cancel) = GetDlgItem(Some(dialog), IDCANCEL.0) {
                        let _ = SetFocus(Some(cancel));
                    }
                    return 0;
                }
                SendMessageW(dialog, DM_SETDEFID, Some(WPARAM(IDOK.0 as usize)), None);
                if let Ok(field) = GetDlgItem(Some(dialog), FIELD) {
                    SendMessageW(field, EM_SETLIMITTEXT, Some(WPARAM(4096)), None);
                }
                1
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(dialog, &mut paint);
                let palette = owner_palette(dialog);
                Canvas {
                    dc,
                    dpi: GetDpiForWindow(dialog).max(96),
                    palette,
                }
                .fill(paint.rcPaint, palette.base);
                let _ = EndPaint(dialog, &paint);
                1
            }
            WM_CTLCOLOREDIT => edit_brush(HDC(wparam.0 as *mut _), owner_palette(dialog)),
            WM_CTLCOLORSTATIC => {
                let dc = HDC(wparam.0 as *mut _);
                let palette = owner_palette(dialog);
                if GetDlgCtrlID(HWND(lparam.0 as *mut _)) == FIELD {
                    return edit_brush(dc, palette);
                }
                color_brush(dc, TEXT, palette.base)
            }
            WM_DRAWITEM => {
                let state = GetWindowLongPtrW(dialog, GWLP_USERDATA) as *const TextPrompt;
                let primary = state
                    .as_ref()
                    .and_then(|state| state.review)
                    .map_or("Continue", |(_, action)| action);
                draw_dialog_button(
                    dialog,
                    &*(lparam.0 as *const DRAWITEMSTRUCT),
                    owner_palette(dialog),
                    primary,
                );
                1
            }
            WM_COMMAND if wparam.0 as u16 == IDOK.0 as u16 => {
                let state = GetWindowLongPtrW(dialog, GWLP_USERDATA) as *mut TextPrompt;
                if (*state).review.is_none()
                    && let Ok(field) = GetDlgItem(Some(dialog), FIELD)
                {
                    (*state).text = edit_text(field);
                }
                let _ = EndDialog(dialog, IDOK.0 as isize);
                1
            }
            WM_COMMAND if wparam.0 as u16 == IDCANCEL.0 as u16 => {
                let _ = EndDialog(dialog, IDCANCEL.0 as isize);
                1
            }
            _ => 0,
        }
    }
}

pub fn dark_titlebar(hwnd: HWND) {
    let dark = 1i32;
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            size_of::<i32>() as u32,
        );
    }
}

unsafe extern "system" fn add_site_proc(
    dialog: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> isize {
    unsafe {
        match message {
            WM_INITDIALOG => {
                dark_titlebar(dialog);
                SetWindowLongPtrW(dialog, GWLP_USERDATA, lparam.0);
                SendMessageW(dialog, DM_SETDEFID, Some(WPARAM(IDOK.0 as usize)), None);
                for (id, max) in [(SITE_ADDRESS_ID, 16_384), (SITE_NAME_ID, 128)] {
                    if let Ok(field) = GetDlgItem(Some(dialog), id) {
                        SendMessageW(field, EM_SETLIMITTEXT, Some(WPARAM(max)), None);
                    }
                }
            }
            WM_ERASEBKGND => return 1,
            WM_PAINT => paint_add_site(dialog),
            WM_CTLCOLOREDIT => return edit_brush(HDC(wparam.0 as *mut _), owner_palette(dialog)),
            WM_CTLCOLORSTATIC => {
                let dc = HDC(wparam.0 as *mut _);
                let error = GetDlgCtrlID(HWND(lparam.0 as *mut _)) == SITE_ERROR_ID;
                return color_brush(
                    dc,
                    if error { INVALID } else { TEXT },
                    owner_palette(dialog).base,
                );
            }
            WM_DRAWITEM => draw_dialog_button(
                dialog,
                &*(lparam.0 as *const DRAWITEMSTRUCT),
                owner_palette(dialog),
                "Save",
            ),
            WM_COMMAND => match i32::from(wparam.0 as u16) {
                id @ (SITE_ADDRESS_ID | SITE_NAME_ID) => {
                    let change = (wparam.0 >> 16) as u32;
                    if matches!(change, EN_SETFOCUS | EN_KILLFOCUS) {
                        let _ = InvalidateRect(Some(dialog), None, false);
                    } else if id == SITE_ADDRESS_ID && change == EN_CHANGE {
                        let _ = SetDlgItemTextW(dialog, SITE_ERROR_ID, w!(""));
                    }
                }
                id if id == IDCANCEL.0 => {
                    let _ = EndDialog(dialog, IDCANCEL.0 as isize);
                }
                id if id == IDOK.0 => {
                    let (Ok(address), Ok(name)) = (
                        GetDlgItem(Some(dialog), SITE_ADDRESS_ID),
                        GetDlgItem(Some(dialog), SITE_NAME_ID),
                    ) else {
                        return 0;
                    };
                    let url = match typed_web_address(&edit_text(address)) {
                        Ok(Some(url)) if url.as_str().len() <= 16_384 => url,
                        _ => {
                            let _ = SetDlgItemTextW(
                                dialog,
                                SITE_ERROR_ID,
                                w!("Enter a valid website address, such as example.com."),
                            );
                            let _ = SetFocus(Some(address));
                            return 1;
                        }
                    };
                    let name = edit_text(name);
                    let title = name.trim();
                    let host = url.host_str().unwrap_or_default();
                    let title = if title.is_empty() {
                        host.strip_prefix("www.").unwrap_or(host)
                    } else {
                        title
                    }
                    .to_owned();
                    // This result slot lives until DialogBoxParamW returns.
                    let page = GetWindowLongPtrW(dialog, GWLP_USERDATA) as *mut Option<Page>;
                    *page = Some(Page {
                        url: url.into(),
                        title,
                    });
                    let _ = EndDialog(dialog, IDOK.0 as isize);
                }
                _ => return 0,
            },
            _ => return 0,
        }
    }
    1
}

fn paint_add_site(dialog: HWND) {
    let mut paint = PAINTSTRUCT::default();
    unsafe {
        let dc = BeginPaint(dialog, &mut paint);
        let palette = owner_palette(dialog);
        let canvas = Canvas {
            dc,
            dpi: GetDpiForWindow(dialog).max(96),
            palette,
        };
        canvas.fill(paint.rcPaint, palette.base);
        for id in [SITE_ADDRESS_ID, SITE_NAME_ID] {
            if let Ok(field) = GetDlgItem(Some(dialog), id) {
                let mut bounds = RECT::default();
                let _ = GetWindowRect(field, &mut bounds);
                let mut points = [
                    POINT {
                        x: bounds.left,
                        y: bounds.top,
                    },
                    POINT {
                        x: bounds.right,
                        y: bounds.bottom,
                    },
                ];
                MapWindowPoints(None, Some(dialog), &mut points);
                bounds = rect(points[0].x, points[0].y, points[1].x, points[1].y);
                let _ = InflateRect(&mut bounds, scale(9, canvas.dpi), scale(5, canvas.dpi));
                let border = if GetFocus() == field {
                    palette.accent
                } else {
                    palette.border
                };
                canvas.rounded(bounds, 14, palette.field, Some(border));
            }
        }
        let _ = EndPaint(dialog, &paint);
    }
}

fn draw_dialog_button(
    dialog: HWND,
    item: &DRAWITEMSTRUCT,
    palette: &'static Palette,
    primary: &str,
) {
    let dpi = unsafe { GetDpiForWindow(dialog) }.max(96);
    let canvas = Canvas {
        dc: item.hDC,
        dpi,
        palette,
    };
    let save = item.CtlID == IDOK.0 as u32;
    let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
    let background = match (save, pressed) {
        (true, true) => TEXT,
        (true, false) => palette.accent,
        (false, true) => palette.hover,
        (false, false) => palette.field,
    };
    let border = if item.itemState.0 & ODS_FOCUS.0 != 0 {
        Some(if save { TEXT } else { palette.accent })
    } else if save {
        None
    } else {
        Some(palette.border)
    };
    let font = HFONT(unsafe { SendMessageW(dialog, WM_GETFONT, None, None) }.0 as *mut _);
    canvas.fill(item.rcItem, palette.base);
    canvas.rounded(item.rcItem, 14, background, border);
    canvas.text(
        if save { primary } else { "Cancel" },
        item.rcItem,
        font,
        if save { palette.base } else { TEXT },
        true,
    );
}

pub fn edit_text(field: HWND) -> String {
    unsafe {
        let length = GetWindowTextLengthW(field).max(0) as usize;
        let mut storage = vec![0; length + 1];
        let read = GetWindowTextW(field, &mut storage).max(0) as usize;
        String::from_utf16_lossy(&storage[..read])
    }
}

fn create_edit(
    parent: HWND,
    instance: windows::Win32::Foundation::HINSTANCE,
    id: u16,
) -> Result<HWND> {
    unsafe {
        let edit = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("EDIT"),
            w!(""),
            WS_CHILD | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            0,
            0,
            1,
            1,
            Some(parent),
            Some(HMENU(id as usize as *mut _)),
            Some(instance),
            None,
        )?;
        SendMessageW(edit, EM_SETLIMITTEXT, Some(WPARAM(16_384)), None);
        SendMessageW(edit, EM_SETMARGINS, Some(WPARAM(3)), Some(LPARAM(0)));
        SetWindowSubclass(edit, Some(edit_proc), usize::from(id), 0).ok()?;
        Ok(edit)
    }
}

unsafe extern "system" fn edit_proc(
    edit: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        if message == WM_NCDESTROY {
            let _ = RemoveWindowSubclass(edit, Some(edit_proc), id);
            return DefSubclassProc(edit, message, wparam, lparam);
        }
        let may_change_text = matches!(
            message,
            WM_SETTEXT | WM_CHAR | WM_KEYDOWN | WM_CUT | WM_PASTE | WM_CLEAR | WM_UNDO
        );
        let was_empty = may_change_text && GetWindowTextLengthW(edit) == 0;
        let result = DefSubclassProc(edit, message, wparam, lparam);
        if message == WM_LBUTTONDOWN {
            super::with_browser(GetParent(edit).unwrap_or_default(), |browser| {
                browser.refresh_searches(edit, false);
            });
        }
        if may_change_text && was_empty != (GetWindowTextLengthW(edit) == 0) {
            let _ = InvalidateRect(Some(edit), None, true);
        }
        if matches!(message, WM_PAINT | WM_PRINTCLIENT) && GetWindowTextLengthW(edit) == 0 {
            let dc = if message == WM_PAINT {
                GetDC(Some(edit))
            } else {
                HDC(wparam.0 as *mut _)
            };
            if !dc.0.is_null() {
                let font = HGDIOBJ(SendMessageW(edit, WM_GETFONT, None, None).0 as *mut _);
                let old = SelectObject(dc, font);
                let mode = SetBkMode(dc, TRANSPARENT);
                let color = SetTextColor(dc, MUTED);
                let mut area = RECT::default();
                let _ = GetClientRect(edit, &mut area);
                let mut hint = if id == usize::from(ADDRESS_ID) {
                    "Search or enter address"
                } else {
                    "Search the web or enter an address"
                }
                .encode_utf16()
                .collect::<Vec<_>>();
                DrawTextW(
                    dc,
                    &mut hint,
                    &mut area,
                    DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
                );
                SetTextColor(dc, color);
                SetBkMode(dc, BACKGROUND_MODE(mode as u32));
                SelectObject(dc, old);
                if message == WM_PAINT {
                    ReleaseDC(Some(edit), dc);
                }
            }
        }
        result
    }
}

fn make_font(height: i32, weight: i32, face: PCWSTR) -> HFONT {
    unsafe {
        CreateFontW(
            -height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            face,
        )
    }
}

pub fn edit_brush(dc: HDC, palette: &'static Palette) -> isize {
    color_brush(dc, TEXT, palette.field)
}

fn color_brush(dc: HDC, text: COLORREF, background: COLORREF) -> isize {
    unsafe {
        SetTextColor(dc, text);
        SetBkColor(dc, background);
        SetDCBrushColor(dc, background);
        GetStockObject(DC_BRUSH).0 as isize
    }
}

pub use crate::native_menu::menu;
pub(super) type MenuItem = crate::native_menu::MenuItem<Command>;

pub fn point_at(value: LPARAM) -> POINT {
    POINT {
        x: value.0 as i16 as i32,
        y: (value.0 >> 16) as i16 as i32,
    }
}

pub fn track_pointer(hwnd: HWND) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
    };
    let mut tracking = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe {
        let _ = TrackMouseEvent(&mut tracking);
    }
}

fn contains(area: RECT, point: POINT) -> bool {
    point.x >= area.left && point.x < area.right && point.y >= area.top && point.y < area.bottom
}

fn site_authority(address: &str) -> Option<&str> {
    let (_, authority) = favicon::origin(address)?.split_once("://")?;
    Some(authority.strip_prefix("www.").unwrap_or(authority))
}

fn recent_shortcuts(history: &[Page], indices: &mut [usize]) -> usize {
    let mut count = 0;
    for (index, page) in history.iter().enumerate() {
        if count == indices.len() {
            break;
        }
        if let Some(site) = site_authority(&page.url)
            && indices[..count].iter().any(|&previous| {
                site_authority(&history[previous].url)
                    .is_some_and(|other| other.eq_ignore_ascii_case(site))
            })
        {
            continue;
        }
        indices[count] = index;
        count += 1;
    }
    count
}

fn recent_label(page: &Page) -> &str {
    if let Some(authority) = site_authority(&page.url)
        && !authority.starts_with('[')
        && let Some(host) = authority.split(':').next()
        && host.contains('.')
        && host.parse::<std::net::Ipv4Addr>().is_err()
    {
        return host;
    }
    page.label()
}

#[cfg(test)]
mod home_tests {
    use super::*;

    #[test]
    fn recent_tiles_keep_the_newest_page_per_site_and_respect_the_row_width() {
        let history = [
            "https://www.example.test/search?q=latest",
            "https://example.test/search?q=earlier",
            "http://127.0.0.1:9000/feed",
            "http://127.0.0.1:9001/status",
            "https://other.test/",
        ]
        .map(|url| Page {
            url: url.into(),
            title: String::new(),
        });
        let mut indices = [0; 3];
        assert_eq!(recent_shortcuts(&history, &mut indices), 3);
        assert_eq!(indices, [0, 2, 3]);
    }
}

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

fn scale(value: i32, dpi: u32) -> i32 {
    (value * dpi as i32 + 48) / 96
}

struct Canvas {
    dc: HDC,
    dpi: u32,
    palette: &'static Palette,
}

#[derive(Clone, Copy)]
enum Icon {
    Home,
    Back,
    Forward,
    Reload,
    Close,
    Plus,
    Chevron,
    ChevronUp,
    ExpandRail,
    CollapseRail,
    Download,
    Extensions,
    Menu,
    Settings,
    Search,
    Enter,
    Globe,
    Star,
    StarOn,
    Page,
    Moon,
    Loading,
}

impl Canvas {
    fn wallpaper(&self, bounds: RECT, image: &Wallpaper) {
        let (width, height) = (bounds.right - bounds.left, bounds.bottom - bounds.top);
        if width <= 0 || height <= 0 {
            return;
        }
        let (source_width, source_height) = (image.width as i32, image.height as i32);
        let crop_width = (i64::from(source_height) * i64::from(width) / i64::from(height))
            .clamp(1, i64::from(source_width)) as i32;
        let crop_height = (i64::from(source_width) * i64::from(height) / i64::from(width))
            .clamp(1, i64::from(source_height)) as i32;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: source_width,
                biHeight: -source_height,
                biPlanes: 1,
                biBitCount: 24,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            StretchDIBits(
                self.dc,
                bounds.left,
                bounds.top,
                width,
                height,
                (source_width - crop_width) / 2,
                (source_height - crop_height) / 2,
                crop_width,
                crop_height,
                Some(image.pixels.as_ptr().cast()),
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
        }
    }

    fn site_tile(
        &self,
        ui: &Ui,
        bounds: RECT,
        site: Option<(&Page, &str)>,
        icons: &favicon::Cache,
        hover: bool,
    ) {
        let s = |value| ui.scale(value);
        let icon_left = bounds.left + s(10);
        let icon = rect(icon_left, bounds.top, icon_left + s(24), bounds.bottom);
        let background = if hover {
            self.palette.hover
        } else {
            self.palette.strip
        };
        self.rounded(
            bounds,
            16,
            background,
            Some(if hover {
                self.palette.accent
            } else {
                self.palette.toolbar
            }),
        );
        let label = if let Some((page, label)) = site {
            self.site_icon(ui, icon, page, label, icons, background);
            label
        } else {
            self.icon(icon, Icon::Plus, self.palette.accent);
            "Add site"
        };
        self.text(
            label,
            rect(
                icon.right + s(8),
                bounds.top,
                bounds.right - s(9),
                bounds.bottom,
            ),
            ui.font,
            if hover || site.is_some() {
                TEXT
            } else {
                self.palette.accent
            },
            false,
        );
    }

    fn site_icon(
        &self,
        ui: &Ui,
        bounds: RECT,
        page: &Page,
        label: &str,
        icons: &favicon::Cache,
        background: COLORREF,
    ) {
        if let Some(pixels) = icons.get(&page.url) {
            self.favicon(bounds, background, pixels);
        } else if let Some(initial) = label.chars().take(64).find(|ch| ch.is_alphanumeric()) {
            let initial = initial.to_uppercase().next().unwrap_or(initial);
            self.text(
                initial.encode_utf8(&mut [0; 4]),
                bounds,
                ui.home_heading,
                self.palette.accent,
                true,
            );
        } else {
            self.icon(bounds, Icon::Globe, MUTED);
        }
    }

    fn favicon(&self, bounds: RECT, background: COLORREF, pixels: &[u8; favicon::BYTES]) {
        let mut composite = *pixels;
        let [red, green, blue, _] = background.0.to_le_bytes();
        for pixel in composite.as_chunks_mut::<4>().0 {
            let remaining = u16::from(255 - pixel[3]);
            for (channel, base) in pixel[..3].iter_mut().zip([blue, green, red]) {
                *channel = channel.saturating_add((u16::from(base) * remaining / 255) as u8);
            }
        }
        let side = favicon::SIDE as i32;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: side,
                biHeight: -side,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let display = scale(favicon::SIDE as i32, self.dpi);
        let left = (bounds.left + bounds.right - display) / 2;
        let top = (bounds.top + bounds.bottom - display) / 2;
        unsafe {
            StretchDIBits(
                self.dc,
                left,
                top,
                display,
                display,
                0,
                0,
                side,
                side,
                Some(composite.as_ptr().cast()),
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
        }
    }

    fn fill(&self, area: RECT, color: COLORREF) {
        unsafe {
            SetDCBrushColor(self.dc, color);
            FillRect(self.dc, &area, HBRUSH(GetStockObject(DC_BRUSH).0));
        }
    }

    fn rounded(&self, area: RECT, radius: i32, color: COLORREF, border: Option<COLORREF>) {
        let radius = scale(radius, self.dpi);
        unsafe {
            let brush = SelectObject(self.dc, GetStockObject(DC_BRUSH));
            let pen = SelectObject(
                self.dc,
                GetStockObject(if border.is_some() { DC_PEN } else { NULL_PEN }),
            );
            SetDCBrushColor(self.dc, color);
            if let Some(border) = border {
                SetDCPenColor(self.dc, border);
            }
            let _ = RoundRect(
                self.dc,
                area.left,
                area.top,
                area.right,
                area.bottom,
                radius,
                radius,
            );
            SelectObject(self.dc, pen);
            SelectObject(self.dc, brush);
        }
    }

    fn text(&self, text: &str, mut area: RECT, font: HFONT, color: COLORREF, center: bool) {
        let mut units = text.encode_utf16();
        let mut inline = [0; 128];
        let mut len = 0;
        for (slot, unit) in inline.iter_mut().zip(units.by_ref()) {
            *slot = unit;
            len += 1;
        }
        let mut overflow;
        let text = if let Some(extra) = units.next() {
            overflow = Vec::with_capacity(text.len());
            overflow.extend_from_slice(&inline[..len]);
            overflow.push(extra);
            overflow.extend(units);
            &mut overflow[..]
        } else {
            &mut inline[..len]
        };
        unsafe {
            let old = SelectObject(self.dc, font.into());
            SetBkMode(self.dc, TRANSPARENT);
            SetTextColor(self.dc, color);
            let format = DT_SINGLELINE
                | DT_VCENTER
                | DT_NOPREFIX
                | DT_END_ELLIPSIS
                | if center { DT_CENTER } else { DT_LEFT };
            DrawTextW(self.dc, text, &mut area, format);
            SelectObject(self.dc, old);
        }
    }

    fn button(&self, bounds: RECT, icon: Icon, enabled: bool, hover: bool) {
        if enabled && hover {
            self.rounded(bounds, 8, self.palette.hover, None);
        }
        let color = if !enabled {
            DISABLED
        } else if matches!(icon, Icon::StarOn) {
            self.palette.accent
        } else {
            MUTED
        };
        self.icon(bounds, icon, color);
    }

    fn icon(&self, bounds: RECT, icon: Icon, color: COLORREF) {
        let x = (bounds.left + bounds.right) / 2;
        let y = (bounds.top + bounds.bottom) / 2;
        let s = |value: i32| scale(value.abs(), self.dpi) * value.signum();
        let ellipse = |left, top, right, bottom| unsafe {
            let _ = Ellipse(
                self.dc,
                x + s(left),
                y + s(top),
                x + s(right),
                y + s(bottom),
            );
        };
        let point = |(px, py)| POINT {
            x: x + s(px),
            y: y + s(py),
        };
        let line = |coords: &[(i32, i32)]| {
            let mut inline = [POINT::default(); 11];
            let points = &mut inline[..coords.len()];
            for (target, &coord) in points.iter_mut().zip(coords) {
                *target = point(coord);
            }
            unsafe {
                let _ = Polyline(self.dc, points);
            }
        };
        unsafe {
            let pen = CreatePen(PS_SOLID, s(1).max(1), color);
            let old_pen = SelectObject(self.dc, pen.into());
            let old_brush = SelectObject(self.dc, GetStockObject(NULL_BRUSH));
            match icon {
                Icon::Home => {
                    line(&[(-8, -1), (0, -8), (8, -1)]);
                    line(&[
                        (-6, -2),
                        (-6, 7),
                        (-2, 7),
                        (-2, 2),
                        (2, 2),
                        (2, 7),
                        (6, 7),
                        (6, -2),
                    ]);
                }
                Icon::Back => {
                    line(&[(0, -5), (-5, 0), (0, 5)]);
                    line(&[(-5, 0), (7, 0)]);
                }
                Icon::Forward => {
                    line(&[(0, -5), (5, 0), (0, 5)]);
                    line(&[(-7, 0), (5, 0)]);
                }
                Icon::Reload => {
                    line(&[
                        (6, -2),
                        (4, -5),
                        (0, -7),
                        (-4, -6),
                        (-7, -3),
                        (-7, 3),
                        (-4, 6),
                        (1, 7),
                        (5, 5),
                        (7, 2),
                    ]);
                    line(&[(6, -7), (6, -2), (1, -2)]);
                }
                Icon::Close => {
                    line(&[(-4, -4), (5, 5)]);
                    line(&[(-4, 4), (5, -5)]);
                }
                Icon::Plus => {
                    line(&[(-6, 0), (7, 0)]);
                    line(&[(0, -6), (0, 7)]);
                }
                Icon::Chevron => line(&[(-5, -2), (0, 3), (5, -2)]),
                Icon::ChevronUp => line(&[(-5, 2), (0, -3), (5, 2)]),
                Icon::ExpandRail | Icon::CollapseRail => {
                    line(&[(-8, -6), (8, -6), (8, 6), (-8, 6), (-8, -6)]);
                    line(&[(-3, -6), (-3, 6)]);
                    if matches!(icon, Icon::ExpandRail) {
                        line(&[(1, -2), (4, 0), (1, 2)]);
                    } else {
                        line(&[(4, -2), (1, 0), (4, 2)]);
                    }
                }
                Icon::Download => {
                    line(&[(0, -7), (0, 3)]);
                    line(&[(-4, 0), (0, 4), (4, 0)]);
                    line(&[(-7, 4), (-7, 7), (7, 7), (7, 4)]);
                }
                Icon::Menu => {
                    for offset in [-5, 0, 5] {
                        line(&[(-6, offset), (7, offset)]);
                    }
                }
                Icon::Extensions => {
                    for (left, top) in [(-7, -7), (1, -7), (-7, 1), (1, 1)] {
                        line(&[
                            (left, top),
                            (left + 6, top),
                            (left + 6, top + 6),
                            (left, top + 6),
                            (left, top),
                        ]);
                    }
                }
                Icon::Settings => {
                    ellipse(-3, -3, 4, 4);
                    line(&[
                        (-2, -6),
                        (-1, -8),
                        (2, -8),
                        (3, -6),
                        (5, -5),
                        (7, -5),
                        (8, -2),
                    ]);
                    line(&[(8, -2), (6, 0), (6, 2), (8, 4), (6, 7), (3, 6), (2, 8)]);
                    line(&[(2, 8), (-1, 8), (-3, 6), (-6, 7), (-8, 4), (-6, 2), (-6, 0)]);
                    line(&[(-6, 0), (-8, -2), (-7, -5), (-5, -5), (-2, -6)]);
                }
                Icon::Search => {
                    ellipse(-7, -7, 5, 5);
                    line(&[(3, 3), (8, 8)]);
                }
                Icon::Enter => {
                    line(&[(6, -5), (6, 1), (-6, 1)]);
                    line(&[(-2, -3), (-6, 1), (-2, 5)]);
                }
                Icon::Globe => {
                    ellipse(-7, -7, 8, 8);
                    ellipse(-3, -7, 4, 8);
                    line(&[(-7, 0), (7, 0)]);
                }
                Icon::Star | Icon::StarOn => {
                    let star = [
                        (0, -8),
                        (2, -3),
                        (8, -2),
                        (4, 2),
                        (5, 7),
                        (0, 4),
                        (-5, 7),
                        (-4, 2),
                        (-8, -2),
                        (-2, -3),
                        (0, -8),
                    ];
                    if matches!(icon, Icon::StarOn) {
                        SelectObject(self.dc, GetStockObject(DC_BRUSH));
                        SetDCBrushColor(self.dc, color);
                        let _ = Polygon(self.dc, &star.map(point));
                    } else {
                        line(&star);
                    }
                }
                Icon::Page => {
                    line(&[(-5, -6), (2, -6), (5, -3), (5, 6), (-5, 6), (-5, -6)]);
                    line(&[(1, -5), (1, -2), (4, -2)]);
                }
                Icon::Moon => line(&[
                    (2, -7),
                    (-3, -5),
                    (-6, -1),
                    (-5, 4),
                    (-2, 6),
                    (3, 6),
                    (6, 3),
                    (1, 3),
                    (-1, 0),
                    (-1, -4),
                    (2, -7),
                ]),
                Icon::Loading => ellipse(-5, -5, 6, 6),
            }
            SelectObject(self.dc, old_brush);
            SelectObject(self.dc, old_pen);
            let _ = DeleteObject(pen.into());
        }
    }

    fn brand(&self, icon: HICON, center_x: i32, center_y: i32, size: i32) {
        unsafe {
            let _ = DrawIconEx(
                self.dc,
                center_x - size / 2,
                center_y - size / 2,
                icon,
                size,
                size,
                0,
                None,
                DI_NORMAL,
            );
        }
    }
}
