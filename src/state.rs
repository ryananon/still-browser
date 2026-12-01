use std::fs::{self, File};
use std::io::{self, BufReader, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::navigation::{google_search_query, web_url};

const HISTORY_LIMIT: usize = 250;
const BOOKMARK_LIMIT: usize = 500;
const STATE_SIZE_LIMIT: u64 = 16 * 1024 * 1024;
const STATE_FILE: &str = "browser.json";

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Page {
    pub url: String,
    pub title: String,
}

impl Page {
    pub fn label(&self) -> &str {
        if self.title.is_empty() {
            &self.url
        } else {
            &self.title
        }
    }

    pub fn is_restorable(&self) -> bool {
        self.url.len() <= 16_384 && web_url(&self.url).is_some()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct SavedWindow {
    pub tabs: Vec<Option<Page>>,
    pub active: usize,
}

impl Default for SavedWindow {
    fn default() -> Self {
        Self {
            tabs: vec![None],
            active: 0,
        }
    }
}

impl SavedWindow {
    fn normalize(&mut self) {
        for tab in &mut self.tabs {
            if tab.as_ref().is_some_and(|page| !page.is_restorable()) {
                *tab = None;
            }
        }
        if self.tabs.is_empty() {
            self.tabs.push(None);
        }
        self.active = self.active.min(self.tabs.len() - 1);
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct SavedBrowser {
    #[serde(flatten)]
    pub primary: SavedWindow,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<SavedWindow>,
    pub bookmarks: Vec<Page>,
    pub history: Vec<Page>,
    pub sleep_tabs: bool,
    pub release_tabs: bool,
    pub appearance: Appearance,
    pub bookmarks_expanded: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pinned_extensions: Vec<PinnedExtension>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct PinnedExtension {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default)]
pub struct Appearance {
    pub theme: Theme,
    pub background: Background,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    #[default]
    Still,
    Slate,
    Forest,
    Plum,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Background {
    #[default]
    Theme,
    Solid(u32),
    Image,
}

impl Default for SavedBrowser {
    fn default() -> Self {
        Self {
            primary: SavedWindow::default(),
            windows: Vec::new(),
            bookmarks: Vec::new(),
            history: Vec::new(),
            sleep_tabs: true,
            release_tabs: true,
            appearance: Appearance::default(),
            bookmarks_expanded: false,
            pinned_extensions: Vec::new(),
        }
    }
}

impl SavedBrowser {
    pub fn read(directory: &Path) -> io::Result<Self> {
        let file = match File::open(directory.join(STATE_FILE)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        if file.metadata()?.len() > STATE_SIZE_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Browser data is too large",
            ));
        }
        let mut browser: Self = serde_json::from_reader(BufReader::new(file))?;
        browser.primary.normalize();
        for window in &mut browser.windows {
            window.normalize();
        }
        browser.bookmarks.retain(Page::is_restorable);
        browser.bookmarks.truncate(BOOKMARK_LIMIT);
        browser.pinned_extensions.truncate(8);
        browser.pinned_extensions.retain(|pin| {
            pin.id.len() == 32 && pin.id.bytes().all(|byte| (b'a'..=b'p').contains(&byte))
        });
        browser.history.retain(Page::is_restorable);
        browser.history.truncate(HISTORY_LIMIT);
        Ok(browser)
    }

    pub fn write(&self, directory: &Path) -> io::Result<()> {
        let temporary = directory.join("browser.json.tmp");
        let document = serde_json::to_vec(self)?;
        if document.len() as u64 > STATE_SIZE_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Browser data is too large",
            ));
        }
        let mut file = File::create(&temporary)?;
        file.write_all(&document)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temporary, directory.join(STATE_FILE))
    }

    pub fn record_visit(&mut self, page: Page) {
        if page.is_restorable() {
            self.history.retain(|entry| entry.url != page.url);
            self.history.insert(0, page);
            self.history.truncate(HISTORY_LIMIT);
        }
    }

    pub fn search_suggestions(&self, input: &str) -> Vec<String> {
        const LIMIT: usize = 6;
        let input = input.trim().to_lowercase();
        let mut prefixes = Vec::new();
        let mut other_matches = Vec::new();
        for page in &self.history {
            let Some(query) = google_search_query(&page.url) else {
                continue;
            };
            let query = query.trim();
            if query.is_empty() {
                continue;
            }
            let key = query.to_lowercase();
            let matches = if key.starts_with(&input) {
                &mut prefixes
            } else if key.contains(&input) {
                &mut other_matches
            } else {
                continue;
            };
            if matches.len() < LIMIT && !matches.iter().any(|(_, previous)| *previous == key) {
                matches.push((query.to_owned(), key));
            }
            if prefixes.len() == LIMIT {
                break;
            }
        }
        prefixes
            .into_iter()
            .chain(other_matches)
            .take(LIMIT)
            .map(|(query, _)| query)
            .collect()
    }

    pub fn toggle_bookmark(&mut self, page: Page) -> Option<bool> {
        if let Some(index) = self
            .bookmarks
            .iter()
            .position(|entry| entry.url == page.url)
        {
            self.bookmarks.remove(index);
            return Some(false);
        }
        self.insert_bookmark(page)
    }

    pub fn add_bookmark(&mut self, page: Page) -> Option<bool> {
        if self.bookmarks.iter().any(|entry| entry.url == page.url) {
            return Some(false);
        }
        self.insert_bookmark(page)
    }

    fn insert_bookmark(&mut self, page: Page) -> Option<bool> {
        if self.bookmarks.len() == BOOKMARK_LIMIT || !page.is_restorable() {
            return None;
        }
        self.bookmarks.insert(0, page);
        Some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_original_session_format_and_round_trips_multiple_windows() {
        let old = r#"{"tabs":[{"url":"https://example.com/","title":"Example"},null],"active":1,"sleep_tabs":false}"#;
        let mut browser: SavedBrowser = serde_json::from_str(old).unwrap();
        assert_eq!(browser.primary.active, 1);
        assert_eq!(browser.primary.tabs.len(), 2);
        assert!(browser.windows.is_empty());
        assert!(!browser.sleep_tabs);
        assert!(browser.release_tabs);
        assert_eq!(browser.appearance, Appearance::default());
        assert!(!browser.bookmarks_expanded);

        browser.windows.push(SavedWindow::default());
        browser.appearance = Appearance {
            theme: Theme::Plum,
            background: Background::Solid(0x11_22_33),
        };
        browser.bookmarks_expanded = true;
        let encoded = serde_json::to_string(&browser).unwrap();
        let restored: SavedBrowser = serde_json::from_str(&encoded).unwrap();
        assert_eq!(restored.primary.tabs, browser.primary.tabs);
        assert_eq!(restored.primary.active, browser.primary.active);
        assert_eq!(restored.windows.len(), 1);
        assert_eq!(restored.windows[0].tabs, vec![None]);
        assert_eq!(restored.appearance, browser.appearance);
        assert!(restored.bookmarks_expanded);
    }

    #[test]
    fn visits_are_unique_and_reordered() {
        let mut browser = SavedBrowser::default();
        let first = Page {
            url: "https://example.com/".into(),
            title: "Example".into(),
        };
        let second = Page {
            url: "https://other.example/".into(),
            title: "Other".into(),
        };
        browser.record_visit(first.clone());
        browser.record_visit(second.clone());
        browser.record_visit(first.clone());
        assert_eq!(browser.history, vec![first, second]);
    }

    #[test]
    fn suggests_unique_google_queries_from_existing_history() {
        let data = r#"{"history":[
            {"url":"https://www.google.com/search?q=best+rust+books&sourceid=test","title":""},
            {"url":"https://www.google.com/search?q=Rust+%26+%E6%9D%B1%E4%BA%AC","title":""},
            {"url":"https://www.google.com/search?q=rust+%26+%E6%9D%B1%E4%BA%AC","title":""},
            {"url":"https://www.google.com/search?q=rustacean","title":""},
            {"url":"https://www.google.com/search/other?q=rust","title":""},
            {"url":"https://example.com/search?q=rust","title":""},
            {"url":"https://www.google.com/search?q=+","title":""}
        ]}"#;
        let mut browser: SavedBrowser = serde_json::from_str(data).unwrap();
        assert_eq!(
            browser.search_suggestions(""),
            ["best rust books", "Rust & 東京", "rustacean"]
        );
        assert_eq!(
            browser.search_suggestions(" RUST "),
            ["Rust & 東京", "rustacean", "best rust books"]
        );
        assert!(browser.search_suggestions("unrelated").is_empty());
        for index in 0..10 {
            browser.record_visit(Page {
                url: crate::navigation::search_address(&format!("Rust {index}")),
                title: String::new(),
            });
        }
        assert_eq!(
            browser.search_suggestions("rust"),
            ["Rust 9", "Rust 8", "Rust 7", "Rust 6", "Rust 5", "Rust 4"]
        );
        browser.history.clear();
        assert!(browser.search_suggestions("").is_empty());
    }

    #[test]
    fn bookmarks_toggle_and_ignore_unrestorable_pages() {
        let mut browser = SavedBrowser::default();
        let page = Page {
            url: "https://example.com/".into(),
            title: "Example".into(),
        };
        assert_eq!(browser.add_bookmark(page.clone()), Some(true));
        assert_eq!(browser.add_bookmark(page.clone()), Some(false));
        assert_eq!(browser.bookmarks, vec![page.clone()]);
        assert_eq!(browser.toggle_bookmark(page), Some(false));
        assert_eq!(browser.add_bookmark(Page::default()), None);
        assert_eq!(browser.toggle_bookmark(Page::default()), None);
        assert!(browser.bookmarks.is_empty());
    }
}
