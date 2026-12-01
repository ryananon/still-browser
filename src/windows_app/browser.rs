use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    ScreenToClient,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PCWSTR;

use super::engine::{self, Download, Environment, PendingController, Popup, Renderer};
use super::profile::Profile;
use super::ui::userscripts_window;
use super::ui::{self, MenuItem, Surface, TabLabel, Ui, View};
use super::{
    BROKER, Command, Event, RELEASE_TIMER, SAVE_TIMER, confirm, notify, notify_other_windows,
    post_event, request_window, wide,
};
use super::{EXTENSION_DOWNLOAD_MESSAGE, extension_popup, extensions, favicon, store_package};
use crate::navigation::{destination, search_address};
use crate::state::{Background, Page, PinnedExtension, SavedBrowser, SavedWindow};

const CLOSED_LIMIT: usize = 20;
const RELEASE_DELAY: Duration = Duration::from_secs(10);
// A history entry for the native start page, with no HTML content to ship or render.
const HOME_URL: &str = "about:blank#still-home";

fn discard_failed_install(action: &extensions::Action) {
    if let extensions::Action::Install { directory, .. } = action {
        let _ = std::fs::remove_dir_all(directory);
    }
}

enum Content {
    Blank,
    Unloaded,
    Creating(usize),
    Live(Renderer),
    Failed(String),
}

#[derive(PartialEq, Eq)]
enum Sleep {
    Awake,
    Pending { interrupted: bool },
    Asleep,
}

enum Release {
    Idle,
    Checking { request: usize, due: Instant },
    Ready(Instant),
    Protected,
}

struct Tab {
    content: Content,
    page: Option<Page>,
    requested: Option<String>,
    popup: Option<Popup>,
    popup_opener: Option<usize>,
    navigation: Option<u64>,
    committed_url: Option<String>,
    loading: bool,
    back: bool,
    forward: bool,
    hidden: bool,
    sleep: Sleep,
    release: Release,
    keep_loaded: bool,
}

impl Tab {
    fn new(page: Option<Page>) -> Self {
        let content = if page.is_some() {
            Content::Unloaded
        } else {
            Content::Blank
        };
        Self {
            page,
            content,
            requested: None,
            popup: None,
            popup_opener: None,
            navigation: None,
            committed_url: None,
            loading: false,
            back: false,
            forward: false,
            hidden: false,
            sleep: Sleep::Awake,
            release: Release::Idle,
            keep_loaded: false,
        }
    }

    fn renderer(&self) -> Option<&Renderer> {
        match &self.content {
            Content::Live(renderer) => Some(renderer),
            _ => None,
        }
    }

    fn token(&self) -> Option<usize> {
        match &self.content {
            Content::Creating(token) => Some(*token),
            Content::Live(renderer) => Some(renderer.token),
            _ => None,
        }
    }

    fn is_home(&self) -> bool {
        matches!(self.content, Content::Blank)
            || (matches!(self.content, Content::Live(_))
                && self.page.as_ref().is_some_and(|page| page.url == HOME_URL))
    }

    fn resume_home_renderer(&mut self) {
        if self.is_home() {
            self.hidden = false;
            self.wake_renderer();
        }
    }

    fn wake_renderer(&mut self) {
        // Keep the request pending until its callback arrives, even if the tab has already woken.
        self.sleep = match self.sleep {
            Sleep::Pending { .. } => Sleep::Pending { interrupted: true },
            _ => Sleep::Awake,
        };
        self.release = Release::Idle;
        if let Some(renderer) = self.renderer() {
            renderer.resume();
            renderer.trim(false);
        }
    }

    fn address(&self) -> &str {
        self.requested
            .as_deref()
            .filter(|address| *address != HOME_URL)
            .or_else(|| self.page.as_ref().map(|page| page.url.as_str()))
            .filter(|address| !matches!(*address, "about:blank" | HOME_URL))
            .unwrap_or_default()
    }

    fn saved_page(&self) -> Option<Page> {
        let address = self.address();
        if let Some(page) = self.page.as_ref().filter(|page| page.url == address) {
            return page.is_restorable().then(|| page.clone());
        }
        let page = Page {
            url: address.to_string(),
            title: String::new(),
        };
        page.is_restorable().then_some(page)
    }

    fn title(&self) -> &str {
        if self.is_home() {
            return "New tab";
        }
        self.page
            .as_ref()
            .filter(|page| !page.title.is_empty() || page.url != "about:blank")
            .map(Page::label)
            .or(self
                .requested
                .as_deref()
                .filter(|address| *address != HOME_URL))
            .unwrap_or("New tab")
    }

    fn reset_renderer(&mut self, content: Content) {
        self.popup = None;
        self.content = content;
        self.navigation = None;
        self.committed_url = None;
        self.loading = false;
        self.back = false;
        self.forward = false;
        self.hidden = false;
        self.sleep = Sleep::Awake;
        self.release = Release::Idle;
    }
}

pub struct Browser {
    pub ui: Ui,
    tabs: Vec<Tab>,
    active: usize,
    closed: Vec<Page>,
    profile: Rc<Profile>,
    environment: Option<Environment>,
    starting_engine: bool,
    extension_when_ready: Option<extensions::Action>,
    extension_handoff: Option<(usize, extensions::TemporaryController)>,
    extension_download: Option<mpsc::Receiver<extensions::Result<store_package::Prepared>>>,
    next_token: usize,
    downloads: Vec<Download>,
    minimized: bool,
    fullscreen_requested: bool,
    window_placement: Option<WINDOWPLACEMENT>,
    focus_view: bool,
    bookmark_offset: usize,
    bookmark_wheel_delta: i32,
    saved_sites_focused: bool,
    dirty: bool,
}

impl Browser {
    pub fn new(mut ui: Ui, profile: Rc<Profile>, session: SavedWindow) -> Self {
        ui.apply_appearance(profile.saved.borrow().appearance);
        profile.open_window(ui.hwnd.0 as usize, session.clone());
        let tabs = session.tabs.into_iter().map(Tab::new).collect();
        Self {
            ui,
            tabs,
            active: session.active,
            closed: Vec::new(),
            profile,
            environment: None,
            starting_engine: false,
            extension_when_ready: None,
            extension_handoff: None,
            extension_download: None,
            next_token: 1,
            downloads: Vec::new(),
            minimized: false,
            fullscreen_requested: false,
            window_placement: None,
            focus_view: false,
            bookmark_offset: 0,
            bookmark_wheel_delta: 0,
            saved_sites_focused: false,
            dirty: false,
        }
    }

    pub fn start(&mut self, address: Option<String>) {
        self.activate(true);
        if let Some(address) = address {
            if !self.tabs[self.active].is_home() {
                self.new_tab(None);
            }
            self.open_input(&address);
        }
    }

    fn view<'a>(&'a self, saved: &'a SavedBrowser) -> View<'a> {
        let tab = &self.tabs[self.active];
        let labels = self
            .tabs
            .iter()
            .map(|tab| TabLabel {
                title: tab.title(),
                sleeping: tab.sleep == Sleep::Asleep || matches!(tab.content, Content::Unloaded),
                loading: tab.loading,
            })
            .collect();
        let start = Surface::Start {
            recent: &saved.history,
            saved: &saved.bookmarks,
        };
        let surface = match &tab.content {
            Content::Blank => start,
            Content::Live(_) if tab.is_home() => start,
            Content::Failed(message) => Surface::Error(message),
            Content::Unloaded | Content::Creating(_) => Surface::Waiting,
            Content::Live(_) => Surface::Web,
        };
        View {
            labels,
            active: self.active,
            back: tab.back,
            forward: tab.forward,
            loading: tab.loading,
            bookmarked: saved.bookmarks.iter().any(|page| page.url == tab.address()),
            downloading: !self.downloads.is_empty(),
            fullscreen: self.window_placement.is_some(),
            bookmarks: &saved.bookmarks,
            pinned_extensions: &saved.pinned_extensions,
            bookmarks_expanded: saved.bookmarks_expanded,
            bookmark_offset: self.bookmark_offset,
            saved_sites_focused: self.saved_sites_focused,
            surface,
        }
    }

    pub fn paint(&self) {
        self.ui.paint(
            &self.view(&self.profile.saved.borrow()),
            &self.profile.icons.borrow(),
            &self.profile.extension_icons.borrow(),
            self.profile.wallpaper.borrow().as_ref(),
        );
    }

    fn refresh_visible_icons(&self, view: &View<'_>, layout: &ui::Layout) {
        if view.fullscreen || self.minimized {
            return;
        }
        let home = if let Surface::Start { recent, saved } = view.surface {
            Some(layout.home_pages(recent, saved))
        } else {
            None
        };
        self.profile.icons.borrow_mut().fetch(
            BROKER.with(std::cell::Cell::get),
            layout
                .bookmark_pages(view.bookmarks)
                .chain(home.into_iter().flatten()),
        );
    }

    fn sync_layout(&self) {
        let saved = self.profile.saved.borrow();
        let view = self.view(&saved);
        let layout = self.ui.layout(&view);
        self.ui.position_inputs(&layout, &view);
        self.refresh_visible_icons(&view, &layout);
        drop(saved);
        if !self.minimized
            && let Some(renderer) = self.tabs[self.active].renderer()
        {
            renderer.set_bounds(layout.content);
        }
        self.ui.invalidate();
    }

    pub fn resized(&mut self, minimized: bool) {
        self.ui.dismiss_searches();
        if self.minimized != minimized {
            self.minimized = minimized;
            let active = self.active;
            if minimized {
                self.hide(active);
            } else {
                self.show_active(false);
            }
        }
        self.sync_layout();
    }

    pub fn moved(&mut self) {
        self.ui.dismiss_searches();
        if let Some(renderer) = self.tabs[self.active].renderer() {
            renderer.moved();
        }
    }

    fn update_address(&self, force: bool) {
        let tab = &self.tabs[self.active];
        if force || unsafe { GetFocus() } != self.ui.address {
            self.ui.set_edit(self.ui.address, tab.address());
        }
        let caption = if self.extension_download.is_some() {
            "Still — Preparing extension…".to_owned()
        } else if tab.title() == "New tab" {
            "Still".to_owned()
        } else {
            format!("Still — {}", tab.title())
        };
        let caption = wide(&caption);
        unsafe {
            let _ = SetWindowTextW(self.ui.hwnd, PCWSTR(caption.as_ptr()));
        }
    }

    fn hide(&mut self, index: usize) {
        let tab = &mut self.tabs[index];
        if let Some(renderer) = tab.renderer() {
            renderer.show(false);
            tab.hidden = true;
            self.update_sleep(index);
        }
    }

    fn show_active(&mut self, focus: bool) {
        let index = self.active;
        if self.minimized {
            return;
        }
        self.sync_layout();
        if self.tabs[index].is_home() {
            self.hide(index);
            if focus {
                self.focus_home();
            }
            return;
        }
        let tab = &mut self.tabs[index];
        tab.hidden = false;
        tab.wake_renderer();
        if let Some(renderer) = tab.renderer() {
            renderer.show(true);
            if focus {
                renderer.focus();
            }
        }
    }

    fn activate(&mut self, focus: bool) {
        self.ui.dismiss_searches();
        self.focus_view = focus;
        self.update_address(true);
        self.ui.set_edit(self.ui.search, "");
        self.sync_fullscreen();
        self.sync_layout();
        match self.tabs[self.active].content {
            Content::Unloaded => self.create_active(),
            Content::Live(_) => self.show_active(focus),
            Content::Blank if focus => self.focus_home(),
            _ => {}
        }
    }

    fn select(&mut self, index: usize) {
        if index >= self.tabs.len() || index == self.active {
            return;
        }
        let previous = std::mem::replace(&mut self.active, index);
        self.saved_sites_focused = false;
        self.hide(previous);
        self.activate(true);
        self.schedule_save();
    }

    fn new_tab(&mut self, page: Option<Page>) {
        self.tabs.push(Tab::new(page));
        self.select(self.tabs.len() - 1);
    }

    fn create_active(&mut self) {
        let index = self.active;
        let token = self.next_token;
        self.next_token += 1;
        self.tabs[index].content = Content::Creating(token);
        self.tabs[index].loading = true;
        if let Some(environment) = &self.environment {
            if let Err(error) = engine::create(
                environment,
                self.ui.hwnd,
                token,
                Rc::clone(&self.profile.userscripts),
            ) {
                self.fail(
                    index,
                    format!("Couldn't open this tab. Try reloading. ({})", error.code()),
                );
            }
        } else {
            self.ensure_engine_started();
        }
        self.sync_layout();
    }

    fn ensure_engine_started(&mut self) {
        if !self.starting_engine {
            self.starting_engine = true;
            if let Err(error) =
                engine::start(self.ui.hwnd, &self.profile.directory.join("WebView2"))
            {
                self.engine_ready(Err(error));
            }
        }
    }

    fn engine_ready(&mut self, result: windows::core::Result<Environment>) {
        self.starting_engine = false;
        match result {
            Ok(environment) => {
                for index in 0..self.tabs.len() {
                    if let Content::Creating(token) = self.tabs[index].content
                        && let Err(error) = engine::create(
                            &environment,
                            self.ui.hwnd,
                            token,
                            Rc::clone(&self.profile.userscripts),
                        )
                    {
                        self.fail(
                            index,
                            format!("Couldn't open this tab. Try reloading. ({})", error.code()),
                        );
                    }
                }
                self.environment = Some(environment);
                if let Some(action) = self.extension_when_ready.take() {
                    self.run_extension(action);
                }
            }
            Err(error) => {
                if let Some(action) = self.extension_when_ready.take() {
                    self.profile.extension_busy.set(false);
                    discard_failed_install(&action);
                    self.extension_finished(Err(format!(
                        "Couldn't start WebView2. ({})",
                        error.code()
                    )));
                }
                for index in 0..self.tabs.len() {
                    if matches!(self.tabs[index].content, Content::Creating(_)) {
                        self.fail(index, format!("Couldn't start WebView2. Check that the WebView2 Runtime is installed. ({})", error.code()));
                    }
                }
            }
        }
        self.sync_layout();
    }

    fn renderer_ready(&mut self, token: usize, result: windows::core::Result<PendingController>) {
        let _handoff = self
            .extension_handoff
            .take_if(|(waiting, _)| *waiting == token);
        let Some(index) = self.index_of(token) else {
            if let Ok(controller) = result {
                controller.close();
            }
            return;
        };
        let result = result.and_then(|controller| Renderer::new(controller, self.ui.hwnd, token));
        match result {
            Ok(renderer) => {
                let tab = &mut self.tabs[index];
                let popup = tab.popup.take().filter(|_| tab.requested.is_none());
                let address = tab.address().to_owned();
                let result = if let Some(popup) = popup {
                    tab.loading = false;
                    popup.attach(&renderer)
                } else if !address.is_empty() {
                    renderer.navigate(&address)
                } else {
                    tab.loading = false;
                    Ok(())
                };
                match result {
                    Ok(()) => {
                        self.tabs[index].content = Content::Live(renderer);
                        if index == self.active && !self.minimized {
                            let editor = unsafe { GetFocus() };
                            self.show_active(self.focus_view && editor != self.ui.address);
                        } else {
                            self.hide(index);
                        }
                    }
                    Err(error) => self.fail(
                        index,
                        format!("Couldn't open this page. Try reloading. ({})", error.code()),
                    ),
                }
            }
            Err(error) => self.fail(
                index,
                format!("Couldn't open this tab. Try reloading. ({})", error.code()),
            ),
        }
        self.ui.invalidate();
    }

    fn index_of(&self, token: usize) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.token() == Some(token))
    }

    fn fail(&mut self, index: usize, message: String) {
        self.tabs[index].reset_renderer(Content::Failed(message));
        if index == self.active {
            self.sync_fullscreen();
            self.sync_layout();
        }
    }

    fn open_input(&mut self, input: &str) {
        match destination(input) {
            Ok(Some(address)) => self.open_address(address),
            Ok(None) => {}
            Err(error) => notify(self.ui.hwnd, error),
        }
    }

    fn open_address(&mut self, address: String) {
        self.ui.dismiss_searches();
        if address != HOME_URL {
            self.saved_sites_focused = false;
        }
        self.focus_view = true;
        self.ui.focus(self.ui.hwnd, false);
        let index = self.active;
        let tab = &mut self.tabs[index];
        tab.resume_home_renderer();
        let focus_page = !tab.is_home() && address != HOME_URL;
        tab.requested = Some(address.clone());
        tab.loading = true;
        match &tab.content {
            Content::Live(renderer) => {
                if let Err(error) = renderer.navigate(&address) {
                    self.fail(
                        index,
                        format!("Couldn't open this page. Try reloading. ({})", error.code()),
                    );
                } else if focus_page {
                    renderer.focus();
                }
            }
            Content::Creating(_) => {}
            _ => self.create_active(),
        }
        self.update_address(true);
        self.ui.invalidate();
        self.schedule_save();
    }

    fn focus_home(&self) {
        let target = if self.saved_sites_focused {
            self.ui.hwnd
        } else {
            self.ui.search
        };
        self.ui.focus(target, false);
    }

    pub fn refresh_searches(&mut self, field: HWND, show_recents: bool) {
        if unsafe { GetFocus() } != field {
            return;
        }
        let input = if show_recents {
            String::new()
        } else {
            ui::edit_text(field)
        };
        let queries = self.profile.saved.borrow().search_suggestions(&input);
        self.ui.show_searches(field, queries);
    }

    pub fn move_search_selection(&mut self, field: HWND, down: bool) -> bool {
        if self.ui.move_search_choice(down) {
            return true;
        }
        self.refresh_searches(field, false);
        self.ui.move_search_choice(down)
    }

    pub fn submit_search_suggestion(&mut self, index: Option<usize>) -> bool {
        let Some(query) = self.ui.search_choice(index) else {
            return false;
        };
        self.open_address(search_address(&query));
        true
    }

    pub fn focused_saved_command(&self) -> Option<Command> {
        if !self.saved_sites_focused || !self.tabs[self.active].is_home() {
            return None;
        }
        Some(if self.profile.saved.borrow().bookmarks.is_empty() {
            Command::AddSite
        } else {
            Command::OpenBookmark(0)
        })
    }

    fn open_home(&mut self, saved_sites: bool) {
        self.saved_sites_focused = saved_sites;
        if self.fullscreen_requested {
            self.fullscreen_requested = false;
            self.sync_fullscreen();
        }
        let tab = &mut self.tabs[self.active];
        if tab.is_home() {
            self.focus_home();
        } else if tab.renderer().is_some() {
            self.open_address(HOME_URL.into());
        } else {
            *tab = Tab::new(None);
            self.activate(true);
            self.schedule_save();
        }
    }

    fn update_page(&mut self, index: usize, complete: Option<bool>) {
        let tab = &mut self.tabs[index];
        let Some(renderer) = tab.renderer() else {
            return;
        };
        let was_home = tab.is_home();
        let page = renderer.page();
        let back = renderer.can_go_back();
        let forward = renderer.can_go_forward();
        let mut page_changed = false;
        if !page.url.is_empty() && (page.url != "about:blank" || tab.requested.is_none()) {
            if complete.is_some()
                || tab
                    .page
                    .as_ref()
                    .is_none_or(|previous| previous.url != page.url)
            {
                page_changed = tab.requested.take().is_some();
            }
            if tab.page.as_ref() != Some(&page) {
                tab.page = Some(page.clone());
                page_changed = true;
            }
        }
        let controls_changed = tab.back != back || tab.forward != forward;
        tab.back = back;
        tab.forward = forward;
        let mut saved = self.profile.saved.borrow_mut();
        let history_changed = if complete == Some(true) && page.is_restorable() {
            tab.committed_url = Some(page.url.clone());
            saved.record_visit(page);
            true
        } else if tab.committed_url.as_deref() == Some(&page.url)
            && let Some(visit) = saved.history.iter_mut().find(|visit| visit.url == page.url)
            && !page.title.is_empty()
            && visit.title != page.title
        {
            visit.title = page.title;
            true
        } else {
            false
        };
        drop(saved);
        if index == self.active {
            if was_home != tab.is_home() {
                self.activate(true);
            } else if page_changed {
                self.update_address(false);
            }
        }
        if controls_changed || page_changed || history_changed || complete.is_some() {
            self.ui.invalidate();
        }
        if history_changed {
            notify_other_windows(self.ui.hwnd, || Event::SavedSitesChanged);
        }
        if page_changed || history_changed {
            self.schedule_save();
        }
    }

    fn can_unload(&self, index: usize) -> bool {
        let tab = &self.tabs[index];
        index != self.active
            && !tab.loading
            && tab.popup_opener.is_none()
            && (tab.is_home() || tab.saved_page().is_some())
            && tab.renderer().is_some_and(|renderer| {
                !renderer.playing_audio()
                    && !self.has_download(renderer.token)
                    && !self.has_open_popup(renderer.token)
            })
    }

    fn has_open_popup(&self, token: usize) -> bool {
        self.tabs.iter().any(|tab| tab.popup_opener == Some(token))
    }

    fn unload(&mut self, index: usize) {
        if index < self.tabs.len() && self.can_unload(index) {
            let tab = &mut self.tabs[index];
            if tab.is_home() {
                *tab = Tab::new(None);
            } else {
                tab.reset_renderer(Content::Unloaded);
            }
            self.ui.invalidate();
            self.schedule_save();
        }
    }

    fn has_download(&self, token: usize) -> bool {
        self.downloads
            .iter()
            .any(|download| download.owner == token && download.in_progress())
    }

    fn close_tab(&mut self, index: usize) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        let popup_opener = tab.popup_opener;
        if tab.token().is_some_and(|token| self.has_download(token))
            && !confirm(
                self.ui.hwnd,
                "Closing this tab may interrupt an active download. Close it?",
            )
        {
            return;
        }
        if let Some(page) = tab.saved_page() {
            self.closed.push(page);
            if self.closed.len() > CLOSED_LIMIT {
                self.closed.remove(0);
            }
        }
        self.tabs.remove(index);
        if self.tabs.is_empty() {
            self.tabs.push(Tab::new(None));
        }
        if self.active == index {
            self.saved_sites_focused = false;
            self.active = popup_opener
                .and_then(|token| self.index_of(token))
                .unwrap_or_else(|| index.min(self.tabs.len() - 1));
            self.activate(true);
        } else if self.active > index {
            self.active -= 1;
        }
        self.ui.invalidate();
        self.schedule_save();
        if let Some(opener) = popup_opener.and_then(|token| self.index_of(token)) {
            self.update_sleep(opener);
        }
    }

    pub fn close_window(&mut self) -> bool {
        if self.downloads.iter().any(Download::in_progress)
            && !confirm(
                self.ui.hwnd,
                "Closing Still may interrupt active downloads. Close the browser?",
            )
        {
            return false;
        }
        if let Err(error) = self
            .profile
            .close_window(self.ui.hwnd.0 as usize, self.session())
        {
            notify(
                self.ui.hwnd,
                &format!("Couldn't save the browsing session.\n\n{error}"),
            );
        }
        self.downloads.clear();
        if let Some(action) = self.extension_when_ready.take() {
            discard_failed_install(&action);
            self.profile.extension_busy.set(false);
        }
        if self.extension_download.take().is_some() {
            self.profile.extension_busy.set(false);
        }
        extension_popup::close(self.ui.hwnd);
        self.extension_handoff = None;
        self.tabs.clear();
        self.environment = None;
        true
    }

    fn popup(&mut self, popup: Popup) {
        let Some(opener) = self.index_of(popup.opener) else {
            return;
        };
        let mut tab = Tab::new(None);
        tab.popup_opener = Some(popup.opener);
        tab.popup = Some(popup);
        self.tabs.push(tab);
        self.hide(self.active);
        if opener != self.active {
            self.update_sleep(opener);
        }
        self.active = self.tabs.len() - 1;
        self.focus_view = true;
        self.update_address(true);
        self.sync_fullscreen();
        self.create_active();
    }

    pub fn event(&mut self, event: Event) {
        match event {
            Event::Environment(result) => self.engine_ready(result),
            Event::Controller(token, result) => self.renderer_ready(token, result),
            Event::NavigationStarted(token, navigation) => {
                if let Some(index) = self.index_of(token) {
                    let tab = &mut self.tabs[index];
                    tab.navigation = Some(navigation);
                    tab.loading = true;
                    self.update_sleep(index);
                    self.ui.invalidate();
                }
            }
            Event::NavigationCompleted(token, navigation, success) => {
                if let Some(index) = self.index_of(token)
                    && self.tabs[index].navigation == Some(navigation)
                {
                    self.tabs[index].loading = false;
                    self.tabs[index].navigation = None;
                    self.update_page(index, Some(success));
                    if success {
                        self.request_favicon(index);
                    }
                    if self.tabs[index].is_home() {
                        self.hide(index);
                    } else {
                        self.update_sleep(index);
                    }
                }
            }
            Event::PageChanged(token) => {
                if let Some(index) = self.index_of(token) {
                    self.update_page(index, None);
                }
            }
            Event::FaviconChanged(token) => {
                if let Some(index) = self.index_of(token) {
                    self.request_favicon(index);
                }
            }
            Event::FaviconReady(origin, pixels) => {
                if self.profile.has_site_origin(&origin)
                    && self.profile.icons.borrow_mut().insert(origin, pixels)
                {
                    self.profile.save_icons();
                    self.ui.invalidate();
                    notify_other_windows(self.ui.hwnd, || Event::FaviconCached);
                }
            }
            Event::FaviconCached => self.ui.invalidate(),
            Event::Popup(popup) => self.popup(popup),
            Event::PopupClosed(token) => {
                if let Some(index) = self.index_of(token)
                    && self.tabs[index].popup_opener.is_some()
                {
                    self.close_tab(index);
                }
            }
            Event::ProcessFailed(token, browser) => {
                if let Some(index) = self.index_of(token) {
                    let message = "The page renderer closed. Reload to try again.";
                    if browser {
                        self.environment = None;
                        for index in 0..self.tabs.len() {
                            if self.tabs[index].token().is_some() {
                                self.fail(index, message.into());
                            }
                        }
                    } else {
                        self.fail(index, message.into());
                    }
                    self.downloads.retain(|download| {
                        (!browser && download.owner != token) || download.in_progress()
                    });
                }
            }
            Event::FullscreenChanged(token) => {
                if self.tabs[self.active].token() == Some(token) {
                    self.sync_fullscreen();
                }
            }
            Event::DownloadStarted(download) => {
                if download.in_progress() {
                    let owner = download.owner;
                    self.downloads.push(download);
                    if let Some(index) = self.index_of(owner) {
                        self.update_sleep(index);
                    }
                    self.ui.invalidate();
                }
            }
            Event::DownloadChanged(token) => {
                self.downloads
                    .retain(|download| download.owner != token || download.in_progress());
                if let Some(index) = self.index_of(token) {
                    self.update_sleep(index);
                }
                self.ui.invalidate();
            }
            Event::AudioChanged(token) => {
                if let Some(index) = self.index_of(token) {
                    self.update_sleep(index);
                }
            }
            Event::Suspended(token, success) => self.suspend_finished(token, success),
            Event::ReleaseChecked(token, request, allow) => {
                self.release_checked(token, request, allow)
            }
            Event::ProfileChanged => self.refresh_profile(),
            Event::AppearanceChanged => self.refresh_appearance(),
            Event::BookmarkRailChanged => self.sync_layout(),
            Event::SavedSitesChanged => self.redraw_saved_sites(),
            Event::UserscriptsChanged => self.update_userscripts(),
            Event::UserscriptError(token) => {
                if self.tabs[self.active].token() == Some(token) {
                    userscripts_window::notify(
                        self.ui.hwnd,
                        "Couldn't update userscripts in this tab. Reopen the tab to retry.",
                    );
                }
            }
            Event::Extensions(result) => self.extension_finished(result),
            Event::StoreInstall(token, id) => {
                let tab = &self.tabs[self.active];
                if tab.token() == Some(token)
                    && store_package::store_id(tab.address()).as_ref() == Ok(&id)
                {
                    self.download_extension(id);
                }
            }
            Event::ExtensionPinsChanged => self.sync_layout(),
            Event::Command(command) => self.command(command),
        }
    }

    fn request_favicon(&self, index: usize) {
        let tab = &self.tabs[index];
        if !tab.loading
            && let (Some(url), Some(renderer)) = (&tab.committed_url, tab.renderer())
            && tab.page.as_ref().is_some_and(|page| page.url == *url)
            && let Some(origin) = favicon::origin(url)
        {
            renderer.request_favicon(self.ui.hwnd, origin);
        }
    }

    fn should_sleep(&self, index: usize) -> bool {
        let tab = &self.tabs[index];
        let enabled = self.profile.saved.borrow().sleep_tabs;
        enabled
            && tab.hidden
            && !tab.loading
            && tab.renderer().is_some_and(|renderer| {
                !renderer.playing_audio()
                    && !self.has_download(renderer.token)
                    && !self.has_open_popup(renderer.token)
            })
    }

    fn update_sleep(&mut self, index: usize) {
        if !self.tabs[index].hidden {
            return;
        }
        let should_sleep = self.should_sleep(index);
        if should_sleep {
            self.check_auto_release(index);
        }
        let tab = &mut self.tabs[index];
        if !should_sleep {
            let was_asleep = tab.sleep == Sleep::Asleep;
            tab.wake_renderer();
            if was_asleep {
                self.ui.invalidate();
            }
        } else if tab.sleep == Sleep::Awake
            && let Some(renderer) = tab.renderer()
        {
            renderer.trim(true);
            if renderer.suspend(self.ui.hwnd).is_ok() {
                tab.sleep = Sleep::Pending { interrupted: false };
            }
        }
    }

    fn suspend_finished(&mut self, token: usize, success: bool) {
        let Some(index) = self.index_of(token) else {
            return;
        };
        let should_sleep = self.should_sleep(index);
        let tab = &mut self.tabs[index];
        let Sleep::Pending { interrupted } = tab.sleep else {
            return;
        };
        let asleep =
            success && (!interrupted || tab.renderer().is_some_and(Renderer::is_suspended));
        tab.sleep = if asleep { Sleep::Asleep } else { Sleep::Awake };
        if !should_sleep {
            tab.wake_renderer();
        } else if interrupted && !asleep {
            self.update_sleep(index);
        }
        self.ui.invalidate();
    }

    fn toggle_sleep(&mut self) {
        {
            let mut saved = self.profile.saved.borrow_mut();
            saved.sleep_tabs = !saved.sleep_tabs;
        }
        self.refresh_profile();
        self.schedule_save();
        notify_other_windows(self.ui.hwnd, || Event::ProfileChanged);
    }

    fn toggle_release(&mut self) {
        {
            let mut saved = self.profile.saved.borrow_mut();
            saved.release_tabs = !saved.release_tabs;
        }
        self.refresh_profile();
        self.schedule_save();
        notify_other_windows(self.ui.hwnd, || Event::ProfileChanged);
    }

    fn can_auto_release(&self, index: usize) -> bool {
        let tab = &self.tabs[index];
        let enabled = {
            let saved = self.profile.saved.borrow();
            saved.sleep_tabs && saved.release_tabs
        };
        enabled
            && tab.hidden
            && !tab.keep_loaded
            && !tab.back
            && !tab.forward
            && (tab.is_home() || tab.page.as_ref().is_some_and(Page::is_restorable))
            && self.can_unload(index)
    }

    fn check_auto_release(&mut self, index: usize) {
        let tab = &self.tabs[index];
        if tab.sleep != Sleep::Awake
            || !matches!(tab.release, Release::Idle)
            || !self.can_auto_release(index)
        {
            return;
        }
        let request = self.next_token;
        self.next_token += 1;
        let tab = &mut self.tabs[index];
        if let Some(renderer) = tab.renderer() {
            let due = Instant::now() + RELEASE_DELAY;
            tab.release = if tab.is_home() {
                Release::Ready(due)
            } else if renderer.check_release(self.ui.hwnd, request).is_ok() {
                Release::Checking { request, due }
            } else {
                Release::Protected
            };
            if matches!(tab.release, Release::Ready(_)) {
                self.arm_release_timer();
            }
        }
    }

    fn release_checked(&mut self, token: usize, request: usize, allow: bool) {
        let Some(index) = self.index_of(token) else {
            return;
        };
        let Release::Checking {
            request: expected,
            due,
        } = self.tabs[index].release
        else {
            return;
        };
        if request != expected {
            return;
        }
        self.tabs[index].release = if allow && self.can_auto_release(index) {
            Release::Ready(due)
        } else {
            Release::Protected
        };
        self.arm_release_timer();
    }

    fn arm_release_timer(&self) {
        let next = self
            .tabs
            .iter()
            .filter_map(|tab| match tab.release {
                Release::Ready(due) => Some(due),
                _ => None,
            })
            .min();
        unsafe {
            let _ = KillTimer(Some(self.ui.hwnd), RELEASE_TIMER);
            if let Some(due) = next {
                let ms = (due.saturating_duration_since(Instant::now()).as_millis() + 1)
                    .clamp(10, u32::MAX as u128) as u32;
                SetTimer(Some(self.ui.hwnd), RELEASE_TIMER, ms, None);
            }
        }
    }

    fn release_due_tabs(&mut self) {
        let now = Instant::now();
        for index in 0..self.tabs.len() {
            if matches!(self.tabs[index].release, Release::Ready(due) if due <= now) {
                self.tabs[index].release = Release::Protected;
                if self.tabs[index].sleep == Sleep::Asleep
                    && self.can_auto_release(index)
                    && self.tabs[index]
                        .renderer()
                        .is_some_and(Renderer::is_suspended)
                {
                    self.unload(index);
                }
            }
        }
        self.arm_release_timer();
    }

    fn refresh_profile(&mut self) {
        let release_tabs = self.profile.saved.borrow().release_tabs;
        for index in 0..self.tabs.len() {
            if !release_tabs {
                self.tabs[index].release = Release::Idle;
            }
            self.update_sleep(index);
        }
        self.arm_release_timer();
        self.ui.invalidate();
    }

    pub(super) fn schedule_save(&mut self) {
        if self.profile.save_error.is_none() && !self.dirty {
            self.dirty = true;
            unsafe {
                SetTimer(Some(self.ui.hwnd), SAVE_TIMER, 750, None);
            }
        }
    }

    fn save(&mut self) -> std::io::Result<()> {
        if self.dirty {
            self.profile
                .save_window(self.ui.hwnd.0 as usize, self.session())?;
            self.dirty = false;
        }
        Ok(())
    }

    fn session(&self) -> SavedWindow {
        SavedWindow {
            tabs: self.tabs.iter().map(Tab::saved_page).collect(),
            active: self.active,
        }
    }

    pub fn timer(&mut self, timer: usize) {
        if timer == RELEASE_TIMER {
            self.release_due_tabs();
            return;
        }
        if timer != SAVE_TIMER {
            return;
        }
        unsafe {
            let _ = KillTimer(Some(self.ui.hwnd), SAVE_TIMER);
        }
        if self.save().is_err() {
            unsafe {
                SetTimer(Some(self.ui.hwnd), SAVE_TIMER, 10_000, None);
            }
        }
    }

    fn sync_fullscreen(&mut self) {
        let hwnd = self.ui.hwnd;
        let fullscreen = self.fullscreen_requested
            || self.tabs[self.active]
                .renderer()
                .is_some_and(Renderer::contains_fullscreen_element);
        unsafe {
            if fullscreen && self.window_placement.is_none() {
                let mut placement = WINDOWPLACEMENT {
                    length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                let mut monitor = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetWindowPlacement(hwnd, &mut placement).is_ok()
                    && GetMonitorInfoW(
                        MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
                        &mut monitor,
                    )
                    .as_bool()
                {
                    self.window_placement = Some(placement);
                    SetWindowLongPtrW(
                        hwnd,
                        GWL_STYLE,
                        (WS_POPUP | WS_VISIBLE | WS_CLIPCHILDREN).0 as isize,
                    );
                    let RECT {
                        left,
                        top,
                        right,
                        bottom,
                    } = monitor.rcMonitor;
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOP),
                        left,
                        top,
                        right - left,
                        bottom - top,
                        SWP_FRAMECHANGED | SWP_NOACTIVATE,
                    );
                }
            } else if !fullscreen && let Some(placement) = self.window_placement.take() {
                SetWindowLongPtrW(
                    hwnd,
                    GWL_STYLE,
                    (WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_CLIPCHILDREN).0 as isize,
                );
                let _ = SetWindowPlacement(hwnd, &placement);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
                );
            }
        }
        self.sync_layout();
        self.moved();
    }

    pub fn pointer(&mut self, point: Option<POINT>) {
        let saved = self.profile.saved.borrow();
        let view = self.view(&saved);
        let layout = self.ui.layout(&view);
        let old_hit = self.ui.pointer.and_then(|point| layout.hit(&view, point));
        let new_hit = point.and_then(|point| layout.hit(&view, point));
        let old_rail = self
            .ui
            .pointer
            .is_some_and(|point| layout.rail_contains(point));
        let new_rail = point.is_some_and(|point| layout.rail_contains(point));
        if self.ui.pointer.is_none() && point.is_some() {
            ui::track_pointer(self.ui.hwnd);
        }
        self.ui.pointer = point;
        if old_hit != new_hit || old_rail != new_rail {
            if old_rail && new_rail {
                self.ui.invalidate_rail(&layout);
            } else {
                self.ui.invalidate();
            }
        }
    }

    pub fn bookmark_wheel(&mut self, mut position: POINT, delta: i32) -> bool {
        unsafe {
            let _ = ScreenToClient(self.ui.hwnd, &mut position);
        }
        let on_rail = {
            let saved = self.profile.saved.borrow();
            let view = self.view(&saved);
            self.ui.layout(&view).rail_contains(position)
        };
        if !on_rail {
            return false;
        }
        self.bookmark_wheel_delta += delta;
        let steps = self.bookmark_wheel_delta / WHEEL_DELTA as i32;
        self.bookmark_wheel_delta %= WHEEL_DELTA as i32;
        if steps != 0 {
            self.scroll_bookmarks(-steps * 3);
        }
        true
    }

    fn scroll_bookmarks(&mut self, change: i32) {
        let saved = self.profile.saved.borrow();
        let view = self.view(&saved);
        let layout = self.ui.layout(&view);
        let offset = layout.scroll_bookmarks(change, saved.bookmarks.len());
        drop(saved);
        if self.bookmark_offset != offset {
            self.bookmark_offset = offset;
            let saved = self.profile.saved.borrow();
            let view = self.view(&saved);
            let layout = self.ui.layout(&view);
            self.refresh_visible_icons(&view, &layout);
            self.ui.invalidate_rail(&layout);
        }
    }

    pub fn press(&mut self, point: POINT) {
        self.ui.pressed = self.hit(point);
        if self.ui.pressed.is_some() {
            unsafe {
                SetCapture(self.ui.hwnd);
            }
        }
    }

    pub fn release(&mut self, point: POINT, middle: bool) {
        let pressed = self.ui.pressed.take();
        if pressed.is_some() {
            unsafe {
                let _ = ReleaseCapture();
            }
        }
        let hit = self.hit(point);
        if middle {
            if let Some(Command::Select(index) | Command::Close(index)) = hit {
                self.close_tab(index);
            }
        } else if let Some(command) = hit
            && Some(&command) == pressed.as_ref()
        {
            self.command(command);
        }
    }

    fn hit(&self, point: POINT) -> Option<Command> {
        let saved = self.profile.saved.borrow();
        let view = self.view(&saved);
        self.ui.layout(&view).hit(&view, point)
    }

    pub fn context_menu(&mut self, position: POINT) {
        let mut relative = position;
        unsafe {
            let _ = ScreenToClient(self.ui.hwnd, &mut relative);
        }
        let items = match self.hit(relative) {
            Some(Command::Select(index) | Command::Close(index)) => vec![
                MenuItem::action("New tab", Command::NewTab),
                MenuItem::Action(
                    "Reopen closed tab".into(),
                    Command::Reopen,
                    !self.closed.is_empty(),
                    false,
                ),
                MenuItem::Separator,
                MenuItem::Action(
                    "Keep tab loaded".into(),
                    Command::KeepLoaded(index),
                    true,
                    self.tabs[index].keep_loaded,
                ),
                MenuItem::Action(
                    "Unload tab".into(),
                    Command::Unload(index),
                    self.can_unload(index),
                    false,
                ),
                MenuItem::action("Close tab", Command::Close(index)),
            ],
            Some(Command::OpenBookmark(index)) => {
                let saved = self.profile.saved.borrow();
                let Some(page) = saved.bookmarks.get(index) else {
                    return;
                };
                vec![MenuItem::action(
                    "Remove saved site",
                    Command::RemoveBookmark(page.url.clone()),
                )]
            }
            _ => return,
        };
        if let Some(command) = ui::menu(self.ui.hwnd, position, items, false) {
            self.command(command);
        }
    }

    fn show_menu(&mut self, tabs_only: bool) {
        let can_unload = !tabs_only && (0..self.tabs.len()).any(|index| self.can_unload(index));
        let saved = self.profile.saved.borrow();
        let view = self.view(&saved);
        let layout = self.ui.layout(&view);
        let bounds = if tabs_only {
            layout.tab_list
        } else {
            layout.menu
        };
        let mut position = POINT {
            x: bounds.right,
            y: bounds.bottom,
        };
        unsafe {
            let _ = ClientToScreen(self.ui.hwnd, &mut position);
        }

        let tabs = paginate(
            self.tabs
                .iter()
                .enumerate()
                .map(|(index, tab)| {
                    MenuItem::Action(
                        menu_label(tab.title()),
                        Command::Select(index),
                        true,
                        self.active == index,
                    )
                })
                .collect(),
        );
        let items = if tabs_only {
            tabs
        } else {
            let mut bookmarks = vec![
                MenuItem::action("Go to Saved sites\tAlt+Shift+Home", Command::ShowSavedSites),
                MenuItem::Action(
                    "Expand bookmark rail\tCtrl+Shift+B".into(),
                    Command::ToggleBookmarkRail,
                    !view.fullscreen,
                    view.bookmarks_expanded,
                ),
                MenuItem::Separator,
                MenuItem::Action(
                    if view.bookmarked {
                        "Remove current bookmark"
                    } else {
                        "Bookmark this page"
                    }
                    .into(),
                    Command::Bookmark,
                    self.tabs[self.active].saved_page().is_some(),
                    false,
                ),
                MenuItem::action("Add site…", Command::AddSite),
            ];
            if !saved.bookmarks.is_empty() {
                bookmarks.extend([
                    MenuItem::Separator,
                    MenuItem::Submenu(
                        "Remove a bookmark".into(),
                        paginate(
                            saved
                                .bookmarks
                                .iter()
                                .map(|page| {
                                    MenuItem::action(
                                        menu_label(page.label()),
                                        Command::RemoveBookmark(page.url.clone()),
                                    )
                                })
                                .collect(),
                        ),
                    ),
                ]);
                bookmarks.extend(page_items(&saved.bookmarks));
            }
            let mut history = vec![MenuItem::Action(
                "Clear address history".into(),
                Command::ClearHistory,
                !saved.history.is_empty(),
                false,
            )];
            if !saved.history.is_empty() {
                history.push(MenuItem::Separator);
                history.extend(page_items(&saved.history));
            }
            vec![
                MenuItem::action("New window\tCtrl+N", Command::NewWindow),
                MenuItem::action("New tab\tCtrl+T", Command::NewTab),
                MenuItem::action("Home\tAlt+Home", Command::Home),
                MenuItem::Action(
                    "Reopen closed tab\tCtrl+Shift+T".into(),
                    Command::Reopen,
                    !self.closed.is_empty(),
                    false,
                ),
                MenuItem::Submenu("Open tabs".into(), tabs),
                MenuItem::Separator,
                MenuItem::Submenu("Bookmarks".into(), bookmarks),
                MenuItem::Submenu("History".into(), history),
                MenuItem::action("Downloads\tCtrl+J", Command::Downloads),
                MenuItem::Separator,
                MenuItem::Submenu(
                    "Memory saver".into(),
                    vec![
                        MenuItem::Action(
                            "Sleep background tabs".into(),
                            Command::ToggleSleep,
                            true,
                            saved.sleep_tabs,
                        ),
                        MenuItem::Action(
                            "Release inactive tabs (reload on return)".into(),
                            Command::ToggleRelease,
                            saved.sleep_tabs,
                            saved.release_tabs,
                        ),
                        MenuItem::Action(
                            "Unload inactive tabs…".into(),
                            Command::UnloadInactive,
                            can_unload,
                            false,
                        ),
                    ],
                ),
                MenuItem::Action(
                    "Full screen\tF11".into(),
                    Command::Fullscreen,
                    true,
                    view.fullscreen,
                ),
                MenuItem::action("Settings…", Command::Settings),
                MenuItem::action("Extensions…", Command::Extensions),
                MenuItem::action("Userscripts…\tCtrl+Shift+U", Command::Userscripts),
                MenuItem::action("About Still", Command::About),
            ]
        };
        drop(saved);
        if let Some(command) = ui::menu(self.ui.hwnd, position, items, true) {
            self.command(command);
        }
    }

    fn update_userscripts(&self) {
        let sources = self.profile.userscripts.borrow().sources();
        for renderer in self.tabs.iter().filter_map(Tab::renderer) {
            renderer.set_userscripts(self.ui.hwnd, &sources);
        }
    }

    fn manage_userscripts(&self) {
        if let Some(error) = &self.profile.userscript_error {
            userscripts_window::notify(self.ui.hwnd, error);
        } else if let Err(error) = userscripts_window::show(
            self.ui.hwnd,
            self.profile.directory.clone(),
            Rc::clone(&self.profile.userscripts),
        ) {
            userscripts_window::notify(
                self.ui.hwnd,
                &format!("Couldn't open Userscripts.\n\n{error}"),
            );
        }
    }

    fn install_extension(&mut self) {
        let hwnd = self.ui.hwnd;
        let id = match store_package::store_id(self.tabs[self.active].address()) {
            Ok(id) => id,
            Err(_) => {
                let link = match ui::extension_dialog(hwnd, None) {
                    Ok(Some(link)) => link,
                    Ok(None) => return,
                    Err(error) => {
                        self.extension_finished(Err(error.to_string()));
                        return;
                    }
                };
                match store_package::store_id(&link) {
                    Ok(id) => id,
                    Err(error) => {
                        self.extension_finished(Err(error));
                        return;
                    }
                }
            }
        };
        self.download_extension(id);
    }

    fn download_extension(&mut self, id: String) {
        if !self.claim_extension_operation() {
            return;
        }
        let (send, receive) = mpsc::channel();
        let profile = self.profile.directory.clone();
        let hwnd = self.ui.hwnd.0 as usize;
        let version = extensions::runtime_version();
        match std::thread::Builder::new().spawn(move || {
            let result = store_package::download(&profile, id, &version);
            if send.send(result).is_ok() {
                unsafe {
                    let _ = PostMessageW(
                        Some(windows::Win32::Foundation::HWND(hwnd as *mut _)),
                        EXTENSION_DOWNLOAD_MESSAGE,
                        Default::default(),
                        Default::default(),
                    );
                }
            }
        }) {
            Ok(_) => {
                self.extension_download = Some(receive);
                self.update_address(false);
            }
            Err(error) => {
                self.profile.extension_busy.set(false);
                self.extension_finished(Err(error.to_string()));
            }
        }
    }

    pub fn extension_downloaded(&mut self) {
        let Some(receive) = self.extension_download.take() else {
            return;
        };
        self.update_address(false);
        self.profile.extension_busy.set(false);
        let prepared = match receive.try_recv() {
            Ok(Ok(prepared)) => prepared,
            Ok(Err(error)) => {
                self.extension_finished(Err(error));
                return;
            }
            Err(error) => {
                self.extension_finished(Err(error.to_string()));
                return;
            }
        };
        match ui::extension_dialog(self.ui.hwnd, Some(prepared.review())) {
            Ok(Some(_)) => {}
            Ok(None) => return,
            Err(error) => {
                self.extension_finished(Err(error.to_string()));
                return;
            }
        }
        if !self.claim_extension_operation() {
            return;
        }
        let id = prepared.id.clone();
        match prepared.commit(&self.profile.directory) {
            Ok(directory) => self.queue_extension(extensions::Action::Install { id, directory }),
            Err(error) => {
                self.profile.extension_busy.set(false);
                self.extension_finished(Err(error));
            }
        }
    }

    fn claim_extension_operation(&self) -> bool {
        if self.profile.extension_busy.replace(true) {
            notify(
                self.ui.hwnd,
                "An extension operation is already in progress.",
            );
            return false;
        }
        true
    }

    fn request_extension(&mut self, action: extensions::Action) {
        if matches!(action, extensions::Action::Remove { .. })
            && !confirm(
                self.ui.hwnd,
                "Remove this extension from the Still profile?",
            )
        {
            return;
        }
        if self.claim_extension_operation() {
            self.queue_extension(action);
        }
    }

    fn queue_extension(&mut self, action: extensions::Action) {
        if self.environment.is_some() {
            self.run_extension(action);
        } else {
            self.extension_when_ready = Some(action);
            self.ensure_engine_started();
        }
    }

    fn run_extension(&self, action: extensions::Action) {
        let environment = self
            .environment
            .as_ref()
            .expect("WebView2 environment is ready");
        let busy = Rc::clone(&self.profile.extension_busy);
        let hwnd = self.ui.hwnd;
        let view = self.tabs[self.active].renderer().map(Renderer::webview);
        let cleanup = action.clone();
        extensions::run(
            environment,
            hwnd,
            view,
            self.profile.directory.clone(),
            action,
            move |result| {
                if result.is_err() {
                    discard_failed_install(&cleanup);
                }
                busy.set(false);
                post_event(hwnd, Event::Extensions(result));
            },
        );
    }

    fn extension_finished(&mut self, result: extensions::Result<extensions::Outcome>) {
        match result {
            Ok(extensions::Outcome::Open {
                title,
                url,
                popup,
                handoff,
            }) => self.open_extension(title, url, popup, handoff),
            Ok(extensions::Outcome::Listed { extensions, show }) => {
                if show {
                    self.show_extensions(&extensions);
                }
            }
            Ok(extensions::Outcome::Installed { entry, handoff }) => {
                let mut message = format!("{} was installed.", entry.name);
                if let Ok(manifest) = extensions::manifest(&self.profile.directory, &entry.id) {
                    let launch = manifest
                        .popup()
                        .map(|page| (page, true))
                        .or_else(|| manifest.options().map(|page| (page, false)));
                    if let Some((page, popup)) = launch
                        && let Some(url) = store_package::page_url(&entry.id, page)
                    {
                        self.open_extension(entry.name, url, popup, handoff);
                        return;
                    }
                    if manifest.launch().is_some() {
                        message.push_str("\n\nChoose Open extension page from the Extensions menu to launch it again.");
                    }
                }
                notify(self.ui.hwnd, &message);
            }
            Ok(extensions::Outcome::Enabled { id, enabled }) => {
                extension_popup::close(self.ui.hwnd);
                if !enabled {
                    self.remove_pin(&id);
                }
            }
            Ok(extensions::Outcome::Removed(id)) => {
                extension_popup::close(self.ui.hwnd);
                self.remove_pin(&id);
                if let Some(path) = store_package::directory(&self.profile.directory, &id)
                    && let Err(error) = std::fs::remove_dir_all(path)
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    notify(
                        self.ui.hwnd,
                        &format!(
                            "The extension was removed. Still couldn't delete its local files.\n\n{error}"
                        ),
                    );
                }
                notify(
                    self.ui.hwnd,
                    "Extension removed. Reload affected tabs to apply the change.",
                );
            }
            Err(error) => notify(self.ui.hwnd, &format!("Still extension\n\n{error}")),
        }
    }

    fn open_extension(
        &mut self,
        title: String,
        url: String,
        popup: bool,
        handoff: Option<extensions::TemporaryController>,
    ) {
        if popup {
            if let Some(environment) = &self.environment {
                let saved = self.profile.saved.borrow();
                let layout = self.ui.layout(&self.view(&saved));
                let id = url
                    .strip_prefix("chrome-extension://")
                    .and_then(|url| url.split('/').next());
                let bounds = saved.pinned_extensions[..layout.pin_count]
                    .iter()
                    .position(|pin| Some(pin.id.as_str()) == id)
                    .map_or(layout.extensions, |index| layout.pins[index]);
                let mut anchor = POINT {
                    x: bounds.right,
                    y: bounds.bottom,
                };
                unsafe {
                    let _ = ClientToScreen(self.ui.hwnd, &mut anchor);
                }
                if let Err(error) =
                    extension_popup::open(environment, self.ui.hwnd, anchor, &title, url, handoff)
                {
                    notify(
                        self.ui.hwnd,
                        &format!("Couldn't open the extension popup.\n\n{error}"),
                    );
                }
            }
            return;
        }
        if let Some(index) = self.tabs.iter().position(|tab| tab.address() == url) {
            self.select(index);
        } else {
            self.new_tab(Some(Page { url, title }));
        }
        if let (Content::Creating(token), Some(controller)) =
            (&self.tabs[self.active].content, handoff)
        {
            self.extension_handoff = Some((*token, controller));
        }
    }

    fn show_extensions(&mut self, installed: &[extensions::Installed]) {
        let saved = self.profile.saved.borrow();
        let bounds = self.ui.layout(&self.view(&saved)).extensions;
        let mut position = POINT {
            x: bounds.right,
            y: bounds.bottom,
        };
        unsafe {
            let _ = ClientToScreen(self.ui.hwnd, &mut position);
        }
        let mut items = vec![MenuItem::action(
            if store_package::store_id(self.tabs[self.active].address()).is_ok() {
                "Install this Web Store extension…"
            } else {
                "Install from Chrome Web Store…"
            },
            Command::InstallExtension,
        )];
        for entry in installed {
            let Ok(manifest) = extensions::manifest(&self.profile.directory, &entry.id) else {
                continue;
            };
            let mut entries = Vec::new();
            let open = |popup| {
                Command::Extension(extensions::Action::Open {
                    id: entry.id.clone(),
                    popup,
                })
            };
            if entry.enabled
                && let Some((_, popup)) = manifest.launch()
            {
                let pinned = saved.pinned_extensions.iter().any(|pin| pin.id == entry.id);
                entries.push(MenuItem::action(
                    if popup {
                        "Open popup"
                    } else {
                        "Open extension page"
                    },
                    open(true),
                ));
                entries.push(MenuItem::action(
                    if pinned {
                        "Unpin from toolbar"
                    } else {
                        "Pin to toolbar"
                    },
                    Command::PinExtension(PinnedExtension {
                        id: entry.id.clone(),
                        name: entry.name.clone(),
                    }),
                ));
            }
            if entry.enabled && manifest.options().is_some() {
                entries.push(MenuItem::action("Settings…", open(false)));
            }
            entries.push(MenuItem::action(
                if entry.enabled { "Disable" } else { "Enable" },
                Command::Extension(extensions::Action::Enable {
                    id: entry.id.clone(),
                    enabled: !entry.enabled,
                }),
            ));
            entries.push(MenuItem::action(
                "Remove…",
                Command::Extension(extensions::Action::Remove {
                    id: entry.id.clone(),
                }),
            ));
            items.push(MenuItem::Submenu(menu_label(&entry.name), entries));
        }
        drop(saved);
        if let Some(command) = ui::menu(self.ui.hwnd, position, items, true) {
            self.command(command);
        }
    }

    fn remove_pin(&mut self, id: &str) -> bool {
        let mut saved = self.profile.saved.borrow_mut();
        let count = saved.pinned_extensions.len();
        saved.pinned_extensions.retain(|pin| pin.id != id);
        if saved.pinned_extensions.len() == count {
            return false;
        }
        drop(saved);
        self.profile.extension_icons.borrow_mut().remove(id);
        self.pins_changed();
        true
    }

    fn toggle_pin(&mut self, pin: PinnedExtension) {
        if !self.remove_pin(&pin.id) {
            let mut saved = self.profile.saved.borrow_mut();
            if saved.pinned_extensions.len() >= 8 {
                drop(saved);
                notify(
                    self.ui.hwnd,
                    "Unpin an extension before adding another toolbar shortcut.",
                );
                return;
            }
            if let Some(icon) = extensions::toolbar_icon(&self.profile.directory, &pin.id) {
                self.profile
                    .extension_icons
                    .borrow_mut()
                    .insert(pin.id.clone(), icon);
            }
            saved.pinned_extensions.push(pin);
            drop(saved);
            self.pins_changed();
        }
    }

    fn pins_changed(&mut self) {
        self.schedule_save();
        self.sync_layout();
        notify_other_windows(self.ui.hwnd, || Event::ExtensionPinsChanged);
    }

    fn redraw_saved_sites(&self) {
        let state = self.profile.saved.borrow();
        let view = self.view(&state);
        self.refresh_visible_icons(&view, &self.ui.layout(&view));
        self.ui.invalidate();
    }

    fn refresh_appearance(&mut self) {
        self.ui
            .apply_appearance(self.profile.saved.borrow().appearance);
    }

    fn show_settings(&mut self) {
        let current = self.profile.saved.borrow().appearance;
        let (appearance, wallpaper) = match ui::appearance_dialog(self.ui.hwnd, current) {
            Ok(Some(settings)) => settings,
            Ok(None) => return,
            Err(_) => {
                notify(self.ui.hwnd, "Couldn't open Still's settings.");
                return;
            }
        };
        if current == appearance && wallpaper.is_none() {
            return;
        }
        if let Some(wallpaper) = wallpaper {
            if let Err(error) = wallpaper.write(&self.profile.directory) {
                notify(
                    self.ui.hwnd,
                    &format!("Couldn't save the home image.\n\n{error}"),
                );
                return;
            }
            self.profile.wallpaper.replace(Some(wallpaper));
        } else if appearance.background != Background::Image {
            self.profile.wallpaper.replace(None);
        } else if self.profile.wallpaper.borrow().is_none() {
            self.profile
                .wallpaper
                .replace(super::appearance::Wallpaper::read(&self.profile.directory).ok());
        }
        self.profile.saved.borrow_mut().appearance = appearance;
        self.refresh_appearance();
        self.schedule_save();
        notify_other_windows(self.ui.hwnd, || Event::AppearanceChanged);
    }

    fn saved_sites_changed(&mut self) {
        self.profile.prune_icons();
        self.redraw_saved_sites();
        self.schedule_save();
        notify_other_windows(self.ui.hwnd, || Event::SavedSitesChanged);
    }

    fn add_site(&mut self) {
        let page = match ui::add_site(self.ui.hwnd) {
            Ok(Some(page)) => page,
            Ok(None) => return,
            Err(_) => {
                notify(self.ui.hwnd, "Couldn't open the Add site dialog.");
                return;
            }
        };
        let added = self.profile.saved.borrow_mut().add_bookmark(page);
        match added {
            Some(true) => {
                self.bookmark_offset = 0;
                self.saved_sites_changed();
            }
            Some(false) => notify(self.ui.hwnd, "That site is already saved."),
            None => notify(
                self.ui.hwnd,
                "The bookmark limit has been reached. Remove a saved site to make room.",
            ),
        }
    }

    pub fn command(&mut self, command: Command) {
        if !matches!(
            command,
            Command::Address | Command::Search | Command::Escape
        ) {
            self.ui.dismiss_searches();
        }
        match command {
            Command::NewWindow => request_window(None),
            Command::NewTab => self.new_tab(None),
            Command::CloseActive => self.close_tab(self.active),
            Command::Close(index) => self.close_tab(index),
            Command::Select(index) => self.select(if index == usize::MAX {
                self.tabs.len() - 1
            } else {
                index
            }),
            Command::Cycle(reverse) => self.select(if reverse {
                self.active.checked_sub(1).unwrap_or(self.tabs.len() - 1)
            } else {
                (self.active + 1) % self.tabs.len()
            }),
            Command::Reopen => {
                if let Some(page) = self.closed.pop() {
                    self.new_tab(Some(page));
                }
            }
            Command::TabList => self.show_menu(true),
            Command::Address => {
                if self.fullscreen_requested {
                    self.fullscreen_requested = false;
                    self.sync_fullscreen();
                }
                self.ui.focus(self.ui.address, true);
                self.refresh_searches(self.ui.address, true);
            }
            Command::Search => {
                self.ui.focus(self.ui.search, false);
                self.refresh_searches(self.ui.search, false);
            }
            Command::Submit => {
                let field = if unsafe { GetFocus() } == self.ui.address
                    || !self.tabs[self.active].is_home()
                {
                    self.ui.address
                } else {
                    self.ui.search
                };
                let input = ui::edit_text(field);
                self.open_input(&input);
            }
            Command::Escape => {
                if self.ui.dismiss_searches() {
                    return;
                }
                if self.fullscreen_requested {
                    self.fullscreen_requested = false;
                    self.sync_fullscreen();
                } else if unsafe { GetFocus() } == self.ui.address {
                    self.update_address(true);
                } else if self.focused_saved_command().is_some() {
                    self.open_home(false);
                }
            }
            Command::Home => self.open_home(false),
            Command::ShowSavedSites => self.open_home(true),
            Command::ToggleBookmarkRail => {
                {
                    let mut saved = self.profile.saved.borrow_mut();
                    saved.bookmarks_expanded = !saved.bookmarks_expanded;
                }
                self.sync_layout();
                self.schedule_save();
                notify_other_windows(self.ui.hwnd, || Event::BookmarkRailChanged);
            }
            Command::ScrollBookmarks(change) => self.scroll_bookmarks(change),
            Command::Back | Command::Forward => {
                let tab = &mut self.tabs[self.active];
                if (command == Command::Back && tab.back)
                    || (command == Command::Forward && tab.forward)
                {
                    tab.resume_home_renderer();
                    if let Some(renderer) = tab.renderer() {
                        if command == Command::Back {
                            renderer.go_back();
                        } else {
                            renderer.go_forward();
                        }
                        if !tab.is_home() {
                            renderer.focus();
                        }
                    }
                }
            }
            Command::Reload if self.tabs[self.active].loading => {
                let tab = &mut self.tabs[self.active];
                if let Some(renderer) = tab.renderer() {
                    renderer.stop();
                } else if tab.popup.is_some() {
                    self.close_tab(self.active);
                } else {
                    *tab = Tab::new(None);
                    self.activate(true);
                    self.schedule_save();
                }
            }
            Command::Reload | Command::Refresh => {
                let index = self.active;
                match &self.tabs[index].content {
                    Content::Live(renderer) if !self.tabs[index].is_home() => {
                        let _ = renderer.reload();
                    }
                    Content::Failed(_) | Content::Unloaded => self.create_active(),
                    _ => {}
                }
            }
            Command::Bookmark => {
                if let Some(page) = self.tabs[self.active].saved_page() {
                    let changed = self
                        .profile
                        .saved
                        .borrow_mut()
                        .toggle_bookmark(page)
                        .is_some();
                    if changed {
                        self.saved_sites_changed();
                    } else {
                        notify(
                            self.ui.hwnd,
                            "The bookmark limit has been reached. Remove a bookmark to make room.",
                        );
                    }
                }
            }
            Command::Downloads => {
                let tab = &self.tabs[self.active];
                if (tab.is_home()
                    || tab
                        .renderer()
                        .is_none_or(|renderer| renderer.downloads().is_err()))
                    && std::process::Command::new("explorer.exe")
                        .arg("shell:Downloads")
                        .spawn()
                        .is_err()
                {
                    notify(self.ui.hwnd, "Couldn't open Downloads.");
                }
            }
            Command::Menu => self.show_menu(false),
            Command::Userscripts => self.manage_userscripts(),
            Command::Extensions => self.request_extension(extensions::Action::List { show: true }),
            Command::InstallExtension => self.install_extension(),
            Command::PinExtension(pin) => self.toggle_pin(pin),
            Command::Extension(action) => self.request_extension(action),
            Command::OpenExtensionLink(url) => self.new_tab(Some(Page {
                url,
                title: String::new(),
            })),
            Command::Settings => self.show_settings(),
            Command::AddSite => self.add_site(),
            Command::OpenBookmark(index) | Command::OpenRecent(index) => {
                let address = {
                    let saved = self.profile.saved.borrow();
                    let pages = if matches!(command, Command::OpenRecent(_)) {
                        &saved.history
                    } else {
                        &saved.bookmarks
                    };
                    pages.get(index).map(|page| page.url.clone())
                };
                if let Some(address) = address {
                    self.open_address(address);
                }
            }
            Command::OpenAddress(address) => self.open_address(address),
            Command::ToggleSleep => self.toggle_sleep(),
            Command::ToggleRelease => self.toggle_release(),
            Command::KeepLoaded(index) => {
                if let Some(tab) = self.tabs.get_mut(index) {
                    tab.keep_loaded = !tab.keep_loaded;
                    tab.release = Release::Idle;
                    self.update_sleep(index);
                    self.arm_release_timer();
                }
            }
            Command::Unload(index) => {
                if confirm(
                    self.ui.hwnd,
                    "The tab will reload when you reopen it. Its back history and unsaved page changes may be lost. Unload it?",
                ) {
                    self.unload(index);
                }
            }
            Command::UnloadInactive => {
                if confirm(
                    self.ui.hwnd,
                    "Inactive tabs will reload when you reopen them. Back history and unsaved page changes may be lost. Unload them?",
                ) {
                    for index in 0..self.tabs.len() {
                        self.unload(index);
                    }
                }
            }
            Command::RemoveBookmark(address) => {
                self.profile
                    .saved
                    .borrow_mut()
                    .bookmarks
                    .retain(|page| page.url != address);
                self.saved_sites_changed();
            }
            Command::ClearHistory => {
                if confirm(
                    self.ui.hwnd,
                    "Clear all entries from Still's address history?",
                ) {
                    self.profile.saved.borrow_mut().history.clear();
                    self.saved_sites_changed();
                }
            }
            Command::Fullscreen => {
                self.fullscreen_requested = !self.fullscreen_requested;
                self.sync_fullscreen();
            }
            Command::About => notify(
                self.ui.hwnd,
                concat!(
                    "Still ",
                    env!("CARGO_PKG_VERSION"),
                    "\n\nStill uses Windows WebView2 for websites. Blank tabs need no renderer. Memory saver sleeps eligible tabs immediately and releases unused renderers after ten seconds. Released tabs reload when selected. Right-click a tab and choose Keep tab loaded to keep its live page in memory."
                ),
            ),
        }
    }
}

fn menu_label(label: &str) -> String {
    label
        .chars()
        .filter(|&character| !character.is_control())
        .take(85)
        .collect::<String>()
        .replace('&', "&&")
}

fn page_items(pages: &[Page]) -> Vec<MenuItem> {
    paginate(
        pages
            .iter()
            .map(|page| {
                MenuItem::action(
                    menu_label(page.label()),
                    Command::OpenAddress(page.url.clone()),
                )
            })
            .collect(),
    )
}

fn paginate(items: Vec<MenuItem>) -> Vec<MenuItem> {
    const PER_MENU: usize = 18;
    if items.len() <= PER_MENU {
        return items;
    }
    let mut remaining = items.into_iter();
    let mut pages = Vec::new();
    let mut first = 1;
    loop {
        let page: Vec<_> = remaining.by_ref().take(PER_MENU).collect();
        if page.is_empty() {
            return pages;
        }
        let end = first + page.len() - 1;
        pages.push(MenuItem::Submenu(format!("{first}–{end}"), page));
        first = end + 1;
    }
}
