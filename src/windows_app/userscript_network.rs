use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver};

use serde_json::json;
use url::Url;
use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::core::{Interface, PWSTR, Result, w};

use super::userscript_dependencies::ScriptRequest;
use super::{BROKER, USERSCRIPT_RESPONSE_MESSAGE, userscript_dependencies};
use crate::userscripts::Source;

const PATH: &str = "/.well-known/still-userscript-request";
const MAX_REQUEST: usize = 256 * 1024;
const MAX_PENDING: usize = 12;

thread_local! {
    static NEXT: Cell<usize> = const { Cell::new(1) };
    static PENDING: RefCell<HashMap<usize, Pending>> = RefCell::default();
}

struct Pending {
    environment: ICoreWebView2Environment,
    args: ICoreWebView2WebResourceRequestedEventArgs,
    deferral: ICoreWebView2Deferral,
    receiver: Receiver<Vec<u8>>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        let _ = unsafe { self.deferral.Complete() };
    }
}

pub fn filter(view: &ICoreWebView2) -> Result<()> {
    unsafe {
        view.cast::<ICoreWebView2_22>()?
            .AddWebResourceRequestedFilterWithRequestSourceKinds(
                w!("*://*/.well-known/still-userscript-request"),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_DOCUMENT,
            )
    }
}

pub fn receive(
    view: &ICoreWebView2,
    args: ICoreWebView2WebResourceRequestedEventArgs,
    sources: &[Source],
) -> Result<()> {
    unsafe {
        let request = args.Request()?;
        let headers = request.Headers()?;
        let mut token = PWSTR::null();
        if headers
            .GetHeader(w!("X-Still-Userscript"), &mut token)
            .is_err()
        {
            return Ok(());
        }
        let token = take_pwstr(token);
        if token.is_empty() {
            return Ok(());
        }
        let environment = view.cast::<ICoreWebView2_2>()?.Environment()?;
        let reject = |message: &str| {
            respond(
                &environment,
                &args,
                &serde_json::to_vec(&json!({ "error": message })).expect("serializes"),
            )
        };
        let mut endpoint = PWSTR::null();
        request.Uri(&mut endpoint)?;
        let endpoint = take_pwstr(endpoint);
        let mut origin = PWSTR::null();
        view.Source(&mut origin)?;
        let origin = take_pwstr(origin);
        let (Ok(site), Ok(endpoint)) = (Url::parse(&origin), Url::parse(&endpoint)) else {
            return reject("Invalid userscript request origin.");
        };
        if site.origin() != endpoint.origin() || endpoint.path() != PATH {
            return reject("Invalid userscript request origin.");
        }
        let mut method = PWSTR::null();
        request.Method(&mut method)?;
        let method = take_pwstr(method);
        let Some(policy) = sources
            .iter()
            .filter_map(|script| script.network.as_ref())
            .find(|policy| policy.allows_site(&token, &site))
        else {
            return reject("This page is outside the userscript site rules.");
        };
        if method == "GET" {
            let ready =
                serde_json::to_vec(&json!({ "ready": policy.reply_token() })).expect("serializes");
            return respond(&environment, &args, &ready);
        }
        if method != "POST" {
            return reject("Invalid userscript request method.");
        }
        let Some(data) = read_request(&request) else {
            return reject("Invalid or oversized userscript request.");
        };
        let target = Url::parse(&data.url)
            .ok()
            .filter(|target| policy.allows(&token, &site, target));
        let Some(target) = target else {
            return reject("Destination is outside the userscript @connect rules.");
        };
        if !matches!(data.method.as_str(), "GET" | "HEAD" | "POST") || data.headers.len() > 16 {
            return reject(
                "Still supports GET, HEAD, and POST for cross-origin userscript requests.",
            );
        }
        if PENDING.with(|pending| pending.borrow().len()) >= MAX_PENDING {
            return reject("Too many userscript requests are in progress.");
        }
        // Provide a local response even when a window closes during the request.
        reject("Userscript request interrupted.")?;
        let broker = BROKER.with(Cell::get).0 as usize;
        let id = NEXT.with(|next| {
            let id = next.get();
            next.set(id.wrapping_add(1));
            id
        });
        let (sender, receiver) = mpsc::channel();
        let deferral = args.GetDeferral()?;
        let worker = std::thread::Builder::new().spawn(move || {
            let reply = match userscript_dependencies::script_request(&target, &data) {
                Ok(response) => serde_json::to_vec(&response).unwrap_or_default(),
                Err(error) => {
                    serde_json::to_vec(&json!({ "error": error.to_string() })).unwrap_or_default()
                }
            };
            if sender.send(reply).is_ok() {
                let _ = PostMessageW(
                    Some(HWND(broker as *mut _)),
                    USERSCRIPT_RESPONSE_MESSAGE,
                    WPARAM(id),
                    LPARAM(0),
                );
            }
        });
        if worker.is_err() {
            let result = reject("Couldn't start the userscript request.");
            let _ = deferral.Complete();
            return result;
        }
        PENDING.with(|pending| {
            pending.borrow_mut().insert(
                id,
                Pending {
                    environment,
                    args,
                    deferral,
                    receiver,
                },
            )
        });
        Ok(())
    }
}

fn read_request(request: &ICoreWebView2WebResourceRequest) -> Option<ScriptRequest> {
    unsafe {
        let stream = request.Content().ok()?;
        let mut total = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let mut read = 0;
            stream
                .Read(
                    buffer.as_mut_ptr().cast(),
                    buffer.len() as u32,
                    Some(&mut read),
                )
                .ok()
                .ok()?;
            if read == 0 {
                break;
            }
            if total.len() + read as usize > MAX_REQUEST {
                return None;
            }
            total.extend_from_slice(&buffer[..read as usize]);
        }
        serde_json::from_slice(&total).ok()
    }
}

pub fn finish(id: usize) {
    let pending = PENDING.with(|pending| pending.borrow_mut().remove(&id));
    if let Some(pending) = pending {
        let reply = pending
            .receiver
            .try_recv()
            .unwrap_or_else(|_| b"{\"error\":\"Userscript request interrupted.\"}".to_vec());
        let _ = respond(&pending.environment, &pending.args, &reply);
    }
}

pub fn shutdown() {
    drop(PENDING.with(|pending| std::mem::take(&mut *pending.borrow_mut())));
}

fn respond(
    environment: &ICoreWebView2Environment,
    args: &ICoreWebView2WebResourceRequestedEventArgs,
    body: &[u8],
) -> Result<()> {
    unsafe {
        let stream = SHCreateMemStream(Some(body)).ok_or_else(windows::core::Error::from_thread)?;
        let response = environment.CreateWebResourceResponse(
            &stream,
            200,
            w!("OK"),
            w!("Content-Type: application/json\r\nCache-Control: no-store"),
        )?;
        args.SetResponse(&response)
    }
}
