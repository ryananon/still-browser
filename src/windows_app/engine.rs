use std::cell::{Cell, RefCell};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::Win32::Foundation::{E_POINTER, HWND, RECT};
use windows::core::{BOOL, Error, Interface, PCWSTR, PWSTR, Result};

use super::{Command, Event, favicon, post_event, shortcut, store_package, userscript_network};
use crate::state::Page;
use crate::userscripts::{Sources, Store};

pub type Environment = ICoreWebView2Environment;
type Controller = ICoreWebView2Controller;

pub fn start(hwnd: HWND, profile: &Path) -> Result<()> {
    let path: Vec<u16> = profile.as_os_str().encode_wide().chain([0]).collect();
    let options: ICoreWebView2EnvironmentOptions = CoreWebView2EnvironmentOptions::default().into();
    if let Ok(options) = options.cast::<ICoreWebView2EnvironmentOptions2>() {
        unsafe { options.SetExclusiveUserDataFolderAccess(true)? };
    }
    if let Ok(options) = options.cast::<ICoreWebView2EnvironmentOptions6>() {
        unsafe { options.SetAreBrowserExtensionsEnabled(true)? };
    }
    let callback = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        move |result, environment| {
            post_event(
                hwnd,
                Event::Environment(result.and_then(|()| present(environment))),
            );
            Ok(())
        },
    ));
    unsafe {
        CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            PCWSTR(path.as_ptr()),
            &options,
            &callback,
        )
    }
}

pub fn create(
    environment: &Environment,
    hwnd: HWND,
    token: usize,
    userscripts: Rc<RefCell<Store>>,
) -> Result<()> {
    let callback = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
        move |result, controller| {
            let controller = match result.and_then(|()| present(controller)) {
                Ok(controller) => controller,
                Err(error) => {
                    post_event(hwnd, Event::Controller(token, Err(error)));
                    return Ok(());
                }
            };
            let pending = PendingController {
                controller,
                scripts: None,
            };
            if let Ok(view) = unsafe { pending.controller.CoreWebView2() } {
                let pending = pending.clone();
                let userscripts = Rc::clone(&userscripts);
                let ready = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(
                    move |_, _| {
                        pending.prepare(hwnd, token, userscripts);
                        Ok(())
                    },
                ));
                let script = super::wide(concat!(
                    include_str!("release_guard.js"),
                    "\n",
                    include_str!("store_install.js"),
                ));
                // Register before navigation so early input and input in nested frames count.
                if unsafe {
                    view.AddScriptToExecuteOnDocumentCreated(PCWSTR(script.as_ptr()), &ready)
                }
                .is_ok()
                {
                    return Ok(());
                }
            }
            pending.prepare(hwnd, token, userscripts);
            Ok(())
        },
    ));
    unsafe { environment.CreateCoreWebView2Controller(hwnd, &callback) }
}

#[derive(Clone)]
pub struct PendingController {
    controller: Controller,
    scripts: Option<Rc<ScriptHooks>>,
}

impl PendingController {
    fn prepare(mut self, hwnd: HWND, token: usize, store: Rc<RefCell<Store>>) {
        let sources = store.borrow().sources();
        if self.scripts.is_none() && sources.is_empty() {
            post_event(hwnd, Event::Controller(token, Ok(self)));
            return;
        }
        let Ok(view) = (unsafe { self.controller.CoreWebView2() }) else {
            post_event(hwnd, Event::Controller(token, Ok(self)));
            return;
        };
        let hooks = self.scripts.get_or_insert_with(Rc::default).clone();
        hooks.replace(&view, &sources.clone(), move |failed| {
            if !Rc::ptr_eq(&sources, &store.borrow().sources()) {
                self.prepare(hwnd, token, store);
            } else {
                if failed {
                    post_event(hwnd, Event::UserscriptError(token));
                }
                post_event(hwnd, Event::Controller(token, Ok(self)));
            }
        });
    }

    pub fn close(self) {
        let _ = unsafe { self.controller.Close() };
    }
}

#[derive(Default)]
struct ScriptHooks {
    revision: Cell<usize>,
    ids: RefCell<Vec<String>>,
    requests: RefCell<Sources>,
    network_registered: Cell<bool>,
}

struct RegistrationBatch<F> {
    left: Cell<usize>,
    failed: Cell<bool>,
    finish: RefCell<Option<F>>,
}

impl<F: FnOnce(bool)> RegistrationBatch<F> {
    fn complete(&self, failed: bool) {
        self.failed.set(failed || self.failed.get());
        let left = self.left.get() - 1;
        self.left.set(left);
        if left == 0 {
            let finish = self.finish.take().expect("Registration completes once");
            finish(self.failed.get());
        }
    }
}

impl ScriptHooks {
    fn replace(
        self: &Rc<Self>,
        view: &ICoreWebView2,
        sources: &Sources,
        done: impl FnOnce(bool) + 'static,
    ) {
        let revision = self.revision.get() + 1;
        self.revision.set(revision);
        let mut failed = false;
        if sources.iter().any(|source| source.network.is_some()) {
            self.requests.replace(Rc::clone(sources));
            if !self.network_registered.get() {
                let hooks = Rc::downgrade(self);
                let callback =
                    WebResourceRequestedEventHandler::create(Box::new(move |view, args| {
                        if let (Some(view), Some(args), Some(hooks)) = (view, args, hooks.upgrade())
                        {
                            userscript_network::receive(&view, args, &hooks.requests.borrow())?;
                        }
                        Ok(())
                    }));
                let result = userscript_network::filter(view)
                    .and_then(|()| unsafe { view.add_WebResourceRequested(&callback, &mut 0) });
                self.network_registered.set(result.is_ok());
                failed = result.is_err();
            }
        } else {
            self.requests.take();
        }
        for id in self.ids.take() {
            let id_wide = super::wide(&id);
            if unsafe { view.RemoveScriptToExecuteOnDocumentCreated(PCWSTR(id_wide.as_ptr())) }
                .is_err()
            {
                self.ids.borrow_mut().push(id);
                failed = true;
            }
        }
        if sources.is_empty() || failed {
            done(failed);
            return;
        }
        let batch = Rc::new(RegistrationBatch {
            left: Cell::new(sources.len()),
            failed: Cell::new(false),
            finish: RefCell::new(Some(done)),
        });
        for source in sources.iter() {
            let hooks = Rc::clone(self);
            let target = view.clone();
            let pending = Rc::clone(&batch);
            let callback = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(
                move |result, id| {
                    let mut failed = result.is_err() || id.is_empty();
                    if !failed {
                        if hooks.revision.get() == revision {
                            hooks.ids.borrow_mut().push(id);
                        } else {
                            let id = super::wide(&id);
                            failed = unsafe {
                                target.RemoveScriptToExecuteOnDocumentCreated(PCWSTR(id.as_ptr()))
                            }
                            .is_err();
                        }
                    }
                    pending.complete(failed);
                    Ok(())
                },
            ));
            let source = super::wide(&source.javascript);
            if unsafe {
                view.AddScriptToExecuteOnDocumentCreated(PCWSTR(source.as_ptr()), &callback)
            }
            .is_err()
            {
                batch.complete(true);
            }
        }
    }
}

fn present<T>(value: Option<T>) -> Result<T> {
    value.ok_or_else(|| Error::from_hresult(E_POINTER))
}

pub struct Popup {
    pub opener: usize,
    args: ICoreWebView2NewWindowRequestedEventArgs,
    deferral: ICoreWebView2Deferral,
}

impl Popup {
    pub fn attach(self, renderer: &Renderer) -> Result<()> {
        unsafe { self.args.SetNewWindow(&renderer.view) }
    }
}

impl Drop for Popup {
    fn drop(&mut self) {
        let _ = unsafe { self.deferral.Complete() };
    }
}

pub struct Download {
    pub owner: usize,
    operation: ICoreWebView2DownloadOperation,
    handler: i64,
}

impl Download {
    pub fn in_progress(&self) -> bool {
        let mut state = COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS;
        unsafe { self.operation.State(&mut state) }.is_ok()
            && state == COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS
    }
}

impl Drop for Download {
    fn drop(&mut self) {
        let _ = unsafe { self.operation.remove_StateChanged(self.handler) };
    }
}

pub struct Renderer {
    pub token: usize,
    controller: Controller,
    view: ICoreWebView2,
    scripts: RefCell<Option<Rc<ScriptHooks>>>,
    last_favicon_request: Cell<Option<Instant>>,
}

impl Renderer {
    pub fn new(pending: PendingController, hwnd: HWND, token: usize) -> Result<Self> {
        let PendingController {
            controller,
            scripts,
        } = pending;
        let view = match unsafe { controller.CoreWebView2() } {
            Ok(view) => view,
            Err(error) => {
                let _ = unsafe { controller.Close() };
                return Err(error);
            }
        };
        let renderer = Self {
            token,
            controller,
            view,
            scripts: RefCell::new(scripts),
            last_favicon_request: Cell::new(None),
        };
        renderer.configure(hwnd)?;
        Ok(renderer)
    }

    pub fn set_userscripts(&self, hwnd: HWND, sources: &Sources) {
        let mut current = self.scripts.borrow_mut();
        if current.is_none() && sources.is_empty() {
            return;
        }
        let hooks = current.get_or_insert_with(Rc::default).clone();
        drop(current);
        let token = self.token;
        hooks.replace(&self.view, sources, move |failed| {
            if failed {
                post_event(hwnd, Event::UserscriptError(token));
            }
        });
    }

    fn configure(&self, hwnd: HWND) -> Result<()> {
        let token = self.token;
        let view = &self.view;
        let mut handler = 0;
        // Remote pages need no bridge to the native browser UI or its local data.
        unsafe {
            let settings = view.Settings()?;
            settings.SetAreHostObjectsAllowed(false)?;
            settings.SetIsWebMessageEnabled(false)?;

            self.controller.SetIsVisible(false)?;

            view.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |sender, args| {
                    if let Some(args) = args {
                        let mut destination = PWSTR::null();
                        if args.Uri(&mut destination).is_ok()
                            && let Ok(url) = url::Url::parse(&take_pwstr(destination))
                            && url.host_str() == Some("chromewebstore.google.com")
                            && let Some(sender) = sender
                        {
                            let mut current = PWSTR::null();
                            let mut user = BOOL::default();
                            if args.IsUserInitiated(&mut user).is_ok()
                                && user.as_bool()
                                && sender.Source(&mut current).is_ok()
                                && let Some(id) =
                                    store_package::install_navigation(&take_pwstr(current), &url)
                            {
                                args.SetCancel(true)?;
                                post_event(hwnd, Event::StoreInstall(token, id));
                                return Ok(());
                            }
                        }
                        let mut id = 0;
                        if args.NavigationId(&mut id).is_ok() {
                            post_event(hwnd, Event::NavigationStarted(token, id));
                        }
                    }
                    Ok(())
                })),
                &mut handler,
            )?;
            view.add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |_, args| {
                    if let Some(args) = args {
                        let mut id = 0;
                        let mut success = BOOL::default();
                        if args.NavigationId(&mut id).is_ok()
                            && args.IsSuccess(&mut success).is_ok()
                        {
                            post_event(
                                hwnd,
                                Event::NavigationCompleted(token, id, success.as_bool()),
                            );
                        }
                    }
                    Ok(())
                })),
                &mut handler,
            )?;
            if let Ok(favicons) = view.cast::<ICoreWebView2_15>() {
                let _ = favicons.add_FaviconChanged(
                    &FaviconChangedEventHandler::create(Box::new(move |_, _| {
                        post_event(hwnd, Event::FaviconChanged(token));
                        Ok(())
                    })),
                    &mut handler,
                );
            }
            view.add_SourceChanged(
                &SourceChangedEventHandler::create(Box::new(move |_, _| {
                    post_event(hwnd, Event::PageChanged(token));
                    Ok(())
                })),
                &mut handler,
            )?;
            view.add_DocumentTitleChanged(
                &DocumentTitleChangedEventHandler::create(Box::new(move |_, _| {
                    post_event(hwnd, Event::PageChanged(token));
                    Ok(())
                })),
                &mut handler,
            )?;
            view.add_HistoryChanged(
                &HistoryChangedEventHandler::create(Box::new(move |_, _| {
                    post_event(hwnd, Event::PageChanged(token));
                    Ok(())
                })),
                &mut handler,
            )?;
            view.add_NewWindowRequested(
                &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    args.SetHandled(true)?;
                    let mut requested_by_user = BOOL::default();
                    args.IsUserInitiated(&mut requested_by_user)?;
                    if requested_by_user.as_bool() {
                        let deferral = args.GetDeferral()?;
                        post_event(
                            hwnd,
                            Event::Popup(Popup {
                                opener: token,
                                args,
                                deferral,
                            }),
                        );
                    }
                    Ok(())
                })),
                &mut handler,
            )?;
            view.add_WindowCloseRequested(
                &WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
                    post_event(hwnd, Event::PopupClosed(token));
                    Ok(())
                })),
                &mut handler,
            )?;
            view.add_ProcessFailed(
                &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                    if let Some(args) = args {
                        let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                        args.ProcessFailedKind(&mut kind)?;
                        match kind {
                            COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => {
                                post_event(hwnd, Event::ProcessFailed(token, true))
                            }
                            COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED => {
                                post_event(hwnd, Event::ProcessFailed(token, false))
                            }
                            _ => {}
                        }
                    }
                    Ok(())
                })),
                &mut handler,
            )?;
            view.add_ContainsFullScreenElementChanged(
                &ContainsFullScreenElementChangedEventHandler::create(Box::new(move |_, _| {
                    post_event(hwnd, Event::FullscreenChanged(token));
                    Ok(())
                })),
                &mut handler,
            )?;

            if let Ok(view) = view.cast::<ICoreWebView2_4>() {
                let _ = view.add_DownloadStarting(
                    &DownloadStartingEventHandler::create(Box::new(move |_, args| {
                        if let Some(args) = args {
                            let operation = args.DownloadOperation()?;
                            let mut handler = 0;
                            operation.add_StateChanged(
                                &StateChangedEventHandler::create(Box::new(move |_, _| {
                                    post_event(hwnd, Event::DownloadChanged(token));
                                    Ok(())
                                })),
                                &mut handler,
                            )?;
                            post_event(
                                hwnd,
                                Event::DownloadStarted(Download {
                                    owner: token,
                                    operation,
                                    handler,
                                }),
                            );
                        }
                        Ok(())
                    })),
                    &mut handler,
                );
            }
            if let Ok(view) = view.cast::<ICoreWebView2_8>() {
                let _ = view.add_IsDocumentPlayingAudioChanged(
                    &IsDocumentPlayingAudioChangedEventHandler::create(Box::new(move |_, _| {
                        post_event(hwnd, Event::AudioChanged(token));
                        Ok(())
                    })),
                    &mut handler,
                );
            }

            self.controller.add_AcceleratorKeyPressed(
                &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
                    args.KeyEventKind(&mut kind)?;
                    if matches!(
                        kind,
                        COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                            | COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN
                    ) {
                        let mut key = 0;
                        args.VirtualKey(&mut key)?;
                        if let Some(command) = shortcut(key) {
                            if !matches!(command, Command::Escape) {
                                args.SetHandled(true)?;
                            }
                            post_event(hwnd, Event::Command(command));
                        }
                    }
                    Ok(())
                })),
                &mut handler,
            )?;
        }
        Ok(())
    }

    pub fn page(&self) -> Page {
        let mut url = PWSTR::null();
        let mut title = PWSTR::null();
        unsafe {
            let _ = self.view.Source(&mut url);
            let _ = self.view.DocumentTitle(&mut title);
        }
        Page {
            url: take_pwstr(url),
            title: take_pwstr(title)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(512)
                .collect(),
        }
    }

    pub fn webview(&self) -> &ICoreWebView2 {
        &self.view
    }

    pub fn request_favicon(&self, hwnd: HWND, origin: &str) {
        if self
            .last_favicon_request
            .get()
            .is_some_and(|last| last.elapsed() < Duration::from_millis(350))
        {
            return;
        }
        let Ok(view) = self.view.cast::<ICoreWebView2_15>() else {
            return;
        };
        let mut uri = PWSTR::null();
        unsafe {
            if view.FaviconUri(&mut uri).is_err() || take_pwstr(uri).is_empty() {
                return;
            }
        }
        let origin = origin.to_owned();
        let callback = GetFaviconCompletedHandler::create(Box::new(move |result, stream| {
            if result.is_ok()
                && let Some(pixels) = stream.as_ref().and_then(favicon::read_stream)
            {
                post_event(hwnd, Event::FaviconReady(origin, pixels));
            }
            Ok(())
        }));
        if unsafe { view.GetFavicon(COREWEBVIEW2_FAVICON_IMAGE_FORMAT_PNG, &callback) }.is_ok() {
            self.last_favicon_request.set(Some(Instant::now()));
        }
    }

    pub fn can_go_back(&self) -> bool {
        let mut value = BOOL::default();
        unsafe { self.view.CanGoBack(&mut value) }.is_ok() && value.as_bool()
    }

    pub fn can_go_forward(&self) -> bool {
        let mut value = BOOL::default();
        unsafe { self.view.CanGoForward(&mut value) }.is_ok() && value.as_bool()
    }

    pub fn playing_audio(&self) -> bool {
        let mut value = BOOL::default();
        self.view.cast::<ICoreWebView2_8>().is_ok_and(|view| {
            unsafe { view.IsDocumentPlayingAudio(&mut value) }.is_ok() && value.as_bool()
        })
    }

    pub fn contains_fullscreen_element(&self) -> bool {
        let mut value = BOOL::default();
        unsafe { self.view.ContainsFullScreenElement(&mut value) }.is_ok() && value.as_bool()
    }

    pub fn set_bounds(&self, bounds: RECT) {
        let _ = unsafe { self.controller.SetBounds(bounds) };
    }

    pub fn moved(&self) {
        let _ = unsafe { self.controller.NotifyParentWindowPositionChanged() };
    }

    pub fn show(&self, visible: bool) {
        let _ = unsafe { self.controller.SetIsVisible(visible) };
    }

    pub fn focus(&self) {
        let _ = unsafe {
            self.controller
                .MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC)
        };
    }

    pub fn trim(&self, low: bool) {
        if let Ok(view) = self.view.cast::<ICoreWebView2_19>() {
            let level = if low {
                COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
            } else {
                COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
            };
            let _ = unsafe { view.SetMemoryUsageTargetLevel(level) };
        }
    }

    pub fn suspend(&self, hwnd: HWND) -> Result<()> {
        let token = self.token;
        let callback = TrySuspendCompletedHandler::create(Box::new(move |result, suspended| {
            post_event(hwnd, Event::Suspended(token, result.is_ok() && suspended));
            Ok(())
        }));
        unsafe { self.view.cast::<ICoreWebView2_3>()?.TrySuspend(&callback) }
    }

    pub fn check_release(&self, hwnd: HWND, request: usize) -> Result<()> {
        let token = self.token;
        let callback = ExecuteScriptCompletedHandler::create(Box::new(move |status, value| {
            post_event(
                hwnd,
                Event::ReleaseChecked(token, request, status.is_ok() && value == "true"),
            );
            Ok(())
        }));
        unsafe {
            self.view.ExecuteScript(
                windows::core::w!("window.__stillCanRelease?.() === true"),
                &callback,
            )
        }
    }

    pub fn resume(&self) {
        if let Ok(view) = self.view.cast::<ICoreWebView2_3>() {
            let _ = unsafe { view.Resume() };
        }
    }

    pub fn is_suspended(&self) -> bool {
        let mut suspended = BOOL::default();
        self.view.cast::<ICoreWebView2_3>().is_ok_and(|view| {
            unsafe { view.IsSuspended(&mut suspended) }.is_ok() && suspended.as_bool()
        })
    }

    pub fn navigate(&self, url: &str) -> Result<()> {
        let address = super::wide(url);
        unsafe { self.view.Navigate(PCWSTR(address.as_ptr())) }
    }

    pub fn go_back(&self) {
        if self.can_go_back() {
            let _ = unsafe { self.view.GoBack() };
        }
    }

    pub fn go_forward(&self) {
        if self.can_go_forward() {
            let _ = unsafe { self.view.GoForward() };
        }
    }

    pub fn reload(&self) -> Result<()> {
        unsafe { self.view.Reload() }
    }

    pub fn stop(&self) {
        let _ = unsafe { self.view.Stop() };
    }

    pub fn downloads(&self) -> Result<()> {
        unsafe {
            self.view
                .cast::<ICoreWebView2_9>()?
                .OpenDefaultDownloadDialog()
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        let _ = unsafe { self.controller.Close() };
    }
}
