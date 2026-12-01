use std::io;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use url::Url;
use windows::Win32::Networking::WinHttp::*;
use windows::core::{Error, PCWSTR, w};

use super::{favicon::Http, wide};
use crate::userscripts::{DEPENDENCIES_LIMIT, DEPENDENCY_LIMIT, dependency_url};

pub fn download(urls: &[String]) -> io::Result<Vec<String>> {
    let session = session()?;
    let mut remaining = DEPENDENCIES_LIMIT;
    let deadline = Instant::now() + Duration::from_secs(45);
    urls.iter()
        .map(|address| {
            let url = dependency_url(address)?;
            let response = request(
                &session,
                &url,
                None,
                remaining.min(DEPENDENCY_LIMIT),
                deadline,
            )?;
            if response.status != 200 {
                return Err(io::Error::other(format!(
                    "Library download returned HTTP {} from {}.",
                    response.status,
                    url.host_str().unwrap_or_default(),
                )));
            }
            let source = response.body;
            if source
                .trim_start_matches('\u{feff}')
                .trim_start()
                .starts_with('<')
            {
                return Err(io::Error::other(
                    "A required library returned a webpage instead of JavaScript.",
                ));
            }
            remaining -= source.len();
            Ok(source)
        })
        .collect()
}

#[derive(Deserialize)]
pub struct ScriptRequest {
    pub url: String,
    pub method: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub timeout: u64,
}

#[derive(Serialize)]
pub struct ScriptResponse {
    status: u32,
    headers: String,
    body: String,
}

pub fn script_request(url: &Url, request_data: &ScriptRequest) -> io::Result<ScriptResponse> {
    let session = session()?;
    let deadline = Instant::now() + Duration::from_millis(request_data.timeout.clamp(1, 60_000));
    request(&session, url, Some(request_data), 2 * 1024 * 1024, deadline)
}

fn session() -> io::Result<Http> {
    unsafe {
        let session = handle(WinHttpOpen(
            w!("Still"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ))?;
        WinHttpSetTimeouts(session.0, 5000, 5000, 5000, 8000).map_err(io::Error::other)?;
        Ok(session)
    }
}

fn request(
    session: &Http,
    url: &Url,
    script: Option<&ScriptRequest>,
    limit: usize,
    deadline: Instant,
) -> io::Result<ScriptResponse> {
    let host = wide(url.host_str().expect("validated dependency host"));
    let port = url.port().unwrap_or(443);
    let path = wide(&url[url::Position::BeforePath..url::Position::AfterQuery]);
    let method = wide(script.map_or("GET", |request| request.method.as_str()));
    unsafe {
        let connection = handle(WinHttpConnect(session.0, PCWSTR(host.as_ptr()), port, 0))?;
        let request = handle(WinHttpOpenRequest(
            connection.0,
            PCWSTR(method.as_ptr()),
            PCWSTR(path.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        let disabled =
            WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION | WINHTTP_DISABLE_REDIRECTS;
        WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(&disabled.to_ne_bytes()),
        )
        .map_err(io::Error::other)?;
        let mut headers = Vec::new();
        let mut body = None;
        if let Some(script) = script {
            for (name, value) in &script.headers {
                if !matches!(name.as_str(), "accept" | "content-type" | "authorization")
                    || value.len() > 8192
                    || value.chars().any(char::is_control)
                {
                    return Err(io::Error::other("Unsupported userscript request header."));
                }
                headers.extend(format!("{name}: {value}\r\n").encode_utf16());
            }
            body = script.body.as_deref();
        }
        let size = body.map_or(0, |contents| contents.len() as u32);
        WinHttpSendRequest(
            request.0,
            (!headers.is_empty()).then_some(headers.as_slice()),
            body.map(|contents| contents.as_ptr().cast()),
            size,
            size,
            0,
        )
        .map_err(io::Error::other)?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(io::Error::other)?;
        let mut status = 0u32;
        let mut size = size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status).cast()),
            &mut size,
            std::ptr::null_mut(),
        )
        .map_err(io::Error::other)?;
        if script.is_some() && (300..400).contains(&status) {
            return Err(io::Error::other(
                "Userscript request redirects are disabled.",
            ));
        }
        let mut data = Vec::new();
        let mut buffer = [0; 8192];
        loop {
            if Instant::now() > deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Userscript request timed out.",
                ));
            }
            let mut count = 0;
            WinHttpReadData(
                request.0,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                &mut count,
            )
            .map_err(io::Error::other)?;
            if count == 0 {
                break;
            }
            if data.len() + count as usize > limit {
                return Err(io::Error::other(
                    "The userscript response exceeds the size limit.",
                ));
            }
            data.extend_from_slice(&buffer[..count as usize]);
        }
        let body = String::from_utf8(data).map_err(io::Error::other)?;
        let headers = script.map_or_else(String::new, |_| response_headers(&request));
        Ok(ScriptResponse {
            status,
            headers,
            body,
        })
    }
}

fn response_headers(request: &Http) -> String {
    let mut size = 0u32;
    unsafe {
        let _ = WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_RAW_HEADERS_CRLF,
            PCWSTR::null(),
            None,
            &mut size,
            std::ptr::null_mut(),
        );
        if size == 0 || size > 32 * 1024 || !size.is_multiple_of(2) {
            return String::new();
        }
        let mut buffer = vec![0u16; size as usize / 2];
        if WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_RAW_HEADERS_CRLF,
            PCWSTR::null(),
            Some(buffer.as_mut_ptr().cast()),
            &mut size,
            std::ptr::null_mut(),
        )
        .is_err()
        {
            return String::new();
        }
        let headers = String::from_utf16_lossy(&buffer);
        headers
            .trim_end_matches('\0')
            .lines()
            .skip(1)
            .filter(|line| {
                line.split_once(':').is_some_and(|(name, _)| {
                    !matches!(
                        name.to_ascii_lowercase().as_str(),
                        "set-cookie" | "set-cookie2"
                    )
                })
            })
            .collect::<Vec<_>>()
            .join("\r\n")
    }
}

fn handle(pointer: *mut std::ffi::c_void) -> io::Result<Http> {
    Http::new(pointer).ok_or_else(|| io::Error::other(Error::from_thread()))
}
