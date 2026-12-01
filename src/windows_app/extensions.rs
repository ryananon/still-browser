use std::cell::RefCell;
use std::io::Read;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::rc::Rc;

use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::Win32::Foundation::HWND;
use windows::core::{BOOL, Interface, PCWSTR, PWSTR};

use super::engine::Environment;
use super::favicon;
use super::store_package::{self, Manifest};

pub fn runtime_version() -> String {
    let mut value = PWSTR::null();
    let _ = unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut value) };
    let version = take_pwstr(value);
    version
        .split_whitespace()
        .next()
        .filter(|version| {
            !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        })
        .unwrap_or("158.0.0.0")
        .to_owned()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    List { show: bool },
    Install { id: String, directory: PathBuf },
    Open { id: String, popup: bool },
    Enable { id: String, enabled: bool },
    Remove { id: String },
}

impl Action {
    fn id(&self) -> Option<&str> {
        match self {
            Self::List { .. } => None,
            Self::Install { id, .. }
            | Self::Open { id, .. }
            | Self::Enable { id, .. }
            | Self::Remove { id } => Some(id),
        }
    }
}

#[derive(Clone)]
pub struct Installed {
    pub id: String,
    pub name: String,
    pub enabled: bool,
}

pub enum Outcome {
    Open {
        title: String,
        url: String,
        popup: bool,
        handoff: Option<TemporaryController>,
    },
    Listed {
        extensions: Vec<Installed>,
        show: bool,
    },
    Installed {
        entry: Installed,
        handoff: Option<TemporaryController>,
    },
    Enabled {
        id: String,
        enabled: bool,
    },
    Removed(String),
}

pub struct TemporaryController(ICoreWebView2Controller);

impl Drop for TemporaryController {
    fn drop(&mut self) {
        let _ = unsafe { self.0.Close() };
    }
}

pub type Result<T> = std::result::Result<T, String>;
type Complete = Box<dyn FnOnce(Result<Outcome>)>;

struct Request {
    action: Action,
    profile: PathBuf,
    controller: RefCell<Option<ICoreWebView2Controller>>,
    complete: RefCell<Option<Complete>>,
}

pub fn run(
    environment: &Environment,
    owner: HWND,
    existing_view: Option<&ICoreWebView2>,
    profile: PathBuf,
    action: Action,
    complete: impl FnOnce(Result<Outcome>) + 'static,
) {
    let request = Rc::new(Request {
        action,
        profile,
        controller: RefCell::new(None),
        complete: RefCell::new(Some(Box::new(complete))),
    });
    if let Some(view) = existing_view {
        if let Err(error) = request.start(view) {
            request.finish(Err(error));
        }
        return;
    }
    let pending = Rc::clone(&request);
    let callback = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
        move |result, controller| {
            let started = (|| {
                result.map_err(failure("Creating an extension WebView"))?;
                let controller = controller.ok_or("WebView2 returned no controller.")?;
                pending.controller.replace(Some(controller.clone()));
                unsafe { controller.SetIsVisible(false) }
                    .map_err(failure("Hiding the extension WebView"))?;
                let view = unsafe { controller.CoreWebView2() }
                    .map_err(failure("Getting the extension WebView"))?;
                pending.start(&view)
            })();
            if let Err(error) = started {
                pending.finish(Err(error));
            }
            Ok(())
        },
    ));
    if let Err(error) = unsafe { environment.CreateCoreWebView2Controller(owner, &callback) } {
        request.finish(Err(failure("Requesting an extension WebView")(error)));
    }
}

impl Request {
    fn start(self: &Rc<Self>, view: &ICoreWebView2) -> Result<()> {
        let profile = view
            .cast::<ICoreWebView2_13>()
            .and_then(|view| unsafe { view.Profile() })
            .and_then(|profile| profile.cast::<ICoreWebView2Profile7>())
            .map_err(failure("Opening the WebView2 extension profile"))?;
        self.lookup(profile)
    }

    fn lookup(self: &Rc<Self>, profile: ICoreWebView2Profile7) -> Result<()> {
        let request = Rc::clone(self);
        let target = profile.clone();
        let callback =
            ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(move |result, list| {
                let started = (|| {
                    result.map_err(failure("Reading installed extensions"))?;
                    let list = list.ok_or("WebView2 returned no extension list.")?;
                    request.perform(&target, &list)
                })();
                if let Err(error) = started {
                    request.finish(Err(error));
                }
                Ok(())
            }));
        unsafe { profile.GetBrowserExtensions(&callback) }
            .map_err(failure("Requesting installed extensions"))
    }

    fn perform(
        self: &Rc<Self>,
        profile: &ICoreWebView2Profile7,
        list: &ICoreWebView2BrowserExtensionList,
    ) -> Result<()> {
        let mut count = 0;
        unsafe { list.Count(&mut count) }.map_err(failure("Counting installed extensions"))?;
        if let Action::List { show } = self.action {
            let mut extensions = Vec::new();
            for index in 0..count {
                let extension = unsafe { list.GetValueAtIndex(index) }
                    .map_err(failure("Reading an installed extension"))?;
                extensions.push(installed(&extension)?);
            }
            self.finish(Ok(Outcome::Listed { extensions, show }));
            return Ok(());
        }
        let id = self.action.id().ok_or("No extension selected.")?;
        let mut found = None;
        for index in 0..count {
            let extension = unsafe { list.GetValueAtIndex(index) }
                .map_err(failure("Reading an installed extension"))?;
            if extension_id(&extension)? == id {
                found = Some(extension);
                break;
            }
        }
        match (&self.action, found) {
            (Action::Install { directory, .. }, None) => self.install(profile, directory),
            (Action::Install { .. }, Some(_)) => {
                Err("This extension is already installed in the current profile.".into())
            }
            (Action::Open { .. }, Some(extension)) => self.open(extension),
            (Action::Enable { enabled, .. }, Some(extension)) => self.enable(extension, *enabled),
            (Action::Remove { .. }, Some(extension)) => self.remove(extension),
            _ => Err("The selected extension is no longer installed in this profile.".into()),
        }
    }

    fn install(
        self: &Rc<Self>,
        profile: &ICoreWebView2Profile7,
        directory: &std::path::Path,
    ) -> Result<()> {
        let directory: Vec<_> = directory.as_os_str().encode_wide().chain([0]).collect();
        let request = Rc::clone(self);
        let callback = ProfileAddBrowserExtensionCompletedHandler::create(Box::new(
            move |result, extension| {
                let started = result
                    .map_err(failure("Installing the extension"))
                    .and_then(|()| {
                        let extension =
                            extension.ok_or("WebView2 returned no installed extension.")?;
                        let entry = installed(&extension)?;
                        if Some(entry.id.as_str()) != request.action.id() {
                            return Err(
                                "The installed package has a different extension ID.".into()
                            );
                        }
                        request.finish(Ok(Outcome::Installed {
                            entry,
                            handoff: request.controller.take().map(TemporaryController),
                        }));
                        Ok(())
                    });
                if let Err(error) = started {
                    request.finish(Err(error));
                }
                Ok(())
            },
        ));
        unsafe { profile.AddBrowserExtension(PCWSTR(directory.as_ptr()), &callback) }
            .map_err(failure("Requesting the extension installation"))
    }

    fn open(self: &Rc<Self>, extension: ICoreWebView2BrowserExtension) -> Result<()> {
        let entry = installed(&extension)?;
        if !entry.enabled {
            return Err("Enable this extension before opening it.".into());
        }
        let Action::Open { popup, .. } = self.action else {
            return Err("No extension page selected.".into());
        };
        let manifest = manifest(&self.profile, &entry.id)?;
        let page = if popup {
            manifest.launch()
        } else {
            manifest.options().map(|page| (page, false))
        };
        let Some((url, popup)) = page.and_then(|(page, popup)| {
            store_package::page_url(&entry.id, page).map(|url| (url, popup))
        }) else {
            return Err(if popup {
                "This extension has no toolbar page Still can open."
            } else {
                "This extension has no declared settings page."
            }
            .into());
        };
        self.finish(Ok(Outcome::Open {
            title: entry.name,
            url,
            popup,
            // Keep the runtime alive through the move from the native home page to the first tab.
            handoff: self.controller.take().map(TemporaryController),
        }));
        Ok(())
    }

    fn enable(
        self: &Rc<Self>,
        extension: ICoreWebView2BrowserExtension,
        enabled: bool,
    ) -> Result<()> {
        let request = Rc::clone(self);
        let id = extension_id(&extension)?;
        let callback = BrowserExtensionEnableCompletedHandler::create(Box::new(move |result| {
            request.finish(
                result
                    .map(|()| Outcome::Enabled { id, enabled })
                    .map_err(failure("Updating the extension")),
            );
            Ok(())
        }));
        unsafe { extension.Enable(enabled, &callback) }
            .map_err(failure("Requesting the extension update"))
    }

    fn remove(self: &Rc<Self>, extension: ICoreWebView2BrowserExtension) -> Result<()> {
        let request = Rc::clone(self);
        let id = extension_id(&extension)?;
        let callback = BrowserExtensionRemoveCompletedHandler::create(Box::new(move |result| {
            request.finish(
                result
                    .map(|()| Outcome::Removed(id))
                    .map_err(failure("Removing the extension")),
            );
            Ok(())
        }));
        unsafe { extension.Remove(&callback) }.map_err(failure("Requesting extension removal"))
    }

    fn finish(&self, result: Result<Outcome>) {
        if let Some(controller) = self.controller.take() {
            let _ = unsafe { controller.Close() };
        }
        if let Some(complete) = self.complete.take() {
            complete(result);
        }
    }
}

pub fn manifest(profile: &std::path::Path, id: &str) -> Result<Manifest> {
    Manifest::load(&package_directory(profile, id)?)
}

fn package_directory(profile: &std::path::Path, id: &str) -> Result<PathBuf> {
    if let Some(directory) = store_package::directory(profile, id)
        && directory.join("manifest.json").is_file()
    {
        return Ok(directory);
    }
    Err("Still could not find this extension's manifest.".into())
}

pub fn toolbar_icon(profile: &std::path::Path, id: &str) -> Option<favicon::Pixels> {
    const MAX_IMAGE: u64 = 128 * 1024;
    let directory = package_directory(profile, id).ok()?;
    let icon = Manifest::load(&directory).ok()?.icon()?;
    let mut bytes = Vec::new();
    std::fs::File::open(directory.join(icon))
        .ok()?
        .take(MAX_IMAGE + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_IMAGE {
        return None;
    }
    favicon::decode(&bytes)
}

fn installed(extension: &ICoreWebView2BrowserExtension) -> Result<Installed> {
    let id = extension_id(extension)?;
    let mut name = PWSTR::null();
    let mut enabled = BOOL::default();
    unsafe { extension.Name(&mut name) }.map_err(failure("Reading the extension name"))?;
    let name = take_pwstr(name)
        .chars()
        .filter(|c| !c.is_control())
        .take(100)
        .collect();
    unsafe { extension.IsEnabled(&mut enabled) }.map_err(failure("Reading extension status"))?;
    Ok(Installed {
        id,
        name,
        enabled: enabled.as_bool(),
    })
}

fn extension_id(extension: &ICoreWebView2BrowserExtension) -> Result<String> {
    let mut id = PWSTR::null();
    unsafe { extension.Id(&mut id) }.map_err(failure("Reading the extension ID"))?;
    Ok(take_pwstr(id))
}

fn failure(operation: &str) -> impl FnOnce(windows::core::Error) -> String + '_ {
    move |error| format!("{operation} failed.\n{error}")
}
