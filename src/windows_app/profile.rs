use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;

use super::appearance::Wallpaper;
use super::extensions;
use super::favicon::{self, Cache};
use crate::state::{Background, SavedBrowser, SavedWindow};
use crate::userscripts::Store;

pub struct Profile {
    pub directory: PathBuf,
    pub saved: RefCell<SavedBrowser>,
    pub icons: RefCell<Cache>,
    pub wallpaper: RefCell<Option<Wallpaper>>,
    pub save_error: Option<String>,
    pub userscripts: Rc<RefCell<Store>>,
    pub userscript_error: Option<String>,
    pub extension_busy: Rc<Cell<bool>>,
    pub extension_icons: RefCell<BTreeMap<String, favicon::Pixels>>,
    windows: RefCell<BTreeMap<usize, SavedWindow>>,
    _lock: File,
}

impl Profile {
    pub fn read(directory: PathBuf, lock: File) -> (Self, Vec<SavedWindow>) {
        let (mut saved, save_error) = match SavedBrowser::read(&directory) {
            Ok(saved) => (saved, None),
            Err(error) => (
                SavedBrowser::default(),
                Some(format!(
                    "Still couldn't read its saved browsing data. The original file will be kept for this session.\n\n{error}"
                )),
            ),
        };
        let windows = std::iter::once(std::mem::take(&mut saved.primary))
            .chain(std::mem::take(&mut saved.windows))
            .collect();
        let icons = RefCell::new(Cache::read(&directory));
        let extension_icons = saved
            .pinned_extensions
            .iter()
            .filter_map(|pin| {
                extensions::toolbar_icon(&directory, &pin.id).map(|pixels| (pin.id.clone(), pixels))
            })
            .collect();
        let (userscripts, userscript_error) = match Store::read(&directory) {
            Ok(store) => (store, None),
            Err(error) => (
                Store::default(),
                Some(format!("Couldn't read userscripts.json.\n\n{error}")),
            ),
        };
        let wallpaper = if saved.appearance.background == Background::Image {
            Wallpaper::read(&directory).ok()
        } else {
            None
        };
        (
            Self {
                directory,
                saved: RefCell::new(saved),
                icons,
                wallpaper: RefCell::new(wallpaper),
                save_error,
                userscripts: Rc::new(RefCell::new(userscripts)),
                userscript_error,
                extension_busy: Rc::new(Cell::new(false)),
                extension_icons: RefCell::new(extension_icons),
                windows: RefCell::default(),
                _lock: lock,
            },
            windows,
        )
    }

    pub fn has_site_origin(&self, origin: &str) -> bool {
        let saved = self.saved.borrow();
        saved
            .history
            .iter()
            .chain(&saved.bookmarks)
            .any(|page| favicon::origin(&page.url) == Some(origin))
    }

    pub fn save_icons(&self) {
        let _ = self.icons.borrow_mut().save(&self.directory);
    }

    pub fn prune_icons(&self) {
        self.icons
            .borrow_mut()
            .retain(|origin| self.has_site_origin(origin));
        self.save_icons();
    }

    pub fn save_window(&self, id: usize, session: SavedWindow) -> io::Result<()> {
        self.windows.borrow_mut().insert(id, session);
        self.write()
    }

    pub fn open_window(&self, id: usize, session: SavedWindow) {
        self.windows.borrow_mut().insert(id, session);
    }

    pub fn close_window(&self, id: usize, session: SavedWindow) -> io::Result<()> {
        let mut windows = self.windows.borrow_mut();
        if windows.len() > 1 {
            windows.remove(&id);
        } else {
            windows.insert(id, session);
        }
        drop(windows);
        self.write()
    }

    fn write(&self) -> io::Result<()> {
        self.save_icons();
        if self.save_error.is_some() {
            return Ok(());
        }
        let windows = self.windows.borrow();
        let mut sessions = windows.values();
        let Some(first) = sessions.next() else {
            return Ok(());
        };
        let mut saved = self.saved.borrow_mut();
        saved.primary.clone_from(first);
        saved.windows.extend(sessions.cloned());
        let result = saved.write(&self.directory);
        saved.primary.tabs.clear();
        saved.windows.clear();
        result
    }
}
