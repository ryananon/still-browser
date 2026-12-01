use std::collections::VecDeque;
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IStream};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::core::{PCWSTR, w};

use super::{Apartment, FAVICON_MESSAGE, wide};
use crate::navigation::web_url;
use crate::state::Page;

pub const SIDE: usize = 24;
pub const BYTES: usize = SIDE * SIDE * 4;
const CAPACITY: usize = 32;
const INPUT_LIMIT: usize = 128 * 1024;
const KEY_LIMIT: usize = 300;
const CACHE_FILE: &str = "favicons.bin";
const VERSION: &[u8] = b"STILLIC1";

pub type Pixels = Box<[u8; BYTES]>;
struct Icon {
    origin: String,
    pixels: Pixels,
}

#[derive(Default)]
pub struct Cache {
    icons: Vec<Icon>,
    attempted: VecDeque<String>,
    pending: Vec<String>,
    worker: Option<Receiver<Icon>>,
    dirty: bool,
}

impl Cache {
    pub fn read(directory: &Path) -> Self {
        let Some(mut input) = File::open(directory.join(CACHE_FILE))
            .ok()
            .map(BufReader::new)
        else {
            return Self::default();
        };
        let mut version = [0; 8];
        let mut cache = Self::default();
        if input.read_exact(&mut version).is_err() || version != VERSION {
            return cache;
        }
        for _ in 0..CAPACITY {
            let mut length = [0; 2];
            if input.read_exact(&mut length).is_err() {
                break;
            }
            let length = u16::from_le_bytes(length) as usize;
            if length == 0 || length > KEY_LIMIT {
                break;
            }
            let mut origin = vec![0; length];
            let mut pixels = Box::new([0; BYTES]);
            if input.read_exact(&mut origin).is_err() || input.read_exact(&mut *pixels).is_err() {
                break;
            }
            if let Ok(origin) = String::from_utf8(origin) {
                cache.icons.push(Icon { origin, pixels });
            }
        }
        cache
    }

    pub fn save(&mut self, directory: &Path) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let temporary = directory.join("favicons.tmp");
        let mut out = BufWriter::new(File::create(&temporary)?);
        out.write_all(VERSION)?;
        for icon in &self.icons {
            out.write_all(&(icon.origin.len() as u16).to_le_bytes())?;
            out.write_all(icon.origin.as_bytes())?;
            out.write_all(&*icon.pixels)?;
        }
        out.flush()?;
        drop(out);
        fs::rename(temporary, directory.join(CACHE_FILE))?;
        self.dirty = false;
        Ok(())
    }

    pub fn get(&self, address: &str) -> Option<&[u8; BYTES]> {
        let origin = origin(address)?;
        self.icons
            .iter()
            .find(|icon| icon.origin == origin)
            .map(|icon| &*icon.pixels)
    }

    pub fn insert(&mut self, origin: String, pixels: Pixels) -> bool {
        if let Some(index) = self.icons.iter().position(|icon| icon.origin == origin) {
            if self.icons[index].pixels == pixels {
                return false;
            }
            self.icons.remove(index);
        }
        self.icons.truncate(CAPACITY - 1);
        self.icons.insert(0, Icon { origin, pixels });
        self.dirty = true;
        true
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        let count = self.icons.len();
        self.icons.retain(|icon| keep(&icon.origin));
        self.attempted.retain(|origin| keep(origin));
        self.pending.retain(|origin| keep(origin));
        self.dirty |= self.icons.len() != count;
    }

    pub fn fetch<'a>(&mut self, broker: HWND, pages: impl Iterator<Item = &'a Page>) {
        if broker.0.is_null() {
            return;
        }
        for page in pages {
            if self.pending.len() == CAPACITY {
                break;
            }
            if let Some(site) = origin(&page.url)
                && !self.pending.iter().any(|queued| queued == site)
                && !self.attempted.iter().any(|attempt| attempt == site)
                && self.get(site).is_none()
            {
                self.pending.push(site.to_owned());
            }
        }
        self.start(broker);
    }

    fn start(&mut self, broker: HWND) {
        if self.worker.is_some() || self.pending.is_empty() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let notify = broker.0 as usize;
        let batch = self.pending.clone();
        if std::thread::Builder::new()
            .name("still-favicons".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let wake = || unsafe {
                    let _ = PostMessageW(
                        Some(HWND(notify as *mut _)),
                        FAVICON_MESSAGE,
                        WPARAM(0),
                        LPARAM(0),
                    );
                };
                if let Ok(_apartment) = Apartment::initialize()
                    && let Some(session) = http_session()
                {
                    for origin in batch {
                        if let Some(pixels) = fetch_icon(&session, &origin)
                            && sender.send(Icon { origin, pixels }).is_ok()
                        {
                            wake();
                        }
                    }
                }
                drop(sender);
                wake();
            })
            .is_ok()
        {
            self.worker = Some(receiver);
            self.attempted.extend(self.pending.drain(..));
            while self.attempted.len() > 2 * CAPACITY {
                self.attempted.pop_front();
            }
        }
    }

    pub fn collect(&mut self, broker: HWND, mut keep: impl FnMut(&str) -> bool) -> (bool, bool) {
        let mut changed = false;
        while let Some(worker) = &self.worker {
            match worker.try_recv() {
                Ok(Icon { origin, pixels }) => {
                    // An actual page favicon can arrive while the fallback request is running.
                    if keep(&origin) && self.get(&origin).is_none() {
                        changed |= self.insert(origin, pixels);
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.worker = None;
                    self.start(broker);
                    return (changed, true);
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        (changed, false)
    }
}

pub fn origin(address: &str) -> Option<&str> {
    let (scheme, rest) = address.split_once("://")?;
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#', '\\']).next()?;
    let length = scheme.len() + 3 + authority.len();
    (!authority.is_empty() && !authority.contains('@') && length <= KEY_LIMIT)
        .then(|| &address[..length])
}

pub(super) struct Http(pub(super) *mut c_void);

impl Http {
    pub(super) fn new(handle: *mut c_void) -> Option<Self> {
        (!handle.is_null()).then_some(Self(handle))
    }
}

impl Drop for Http {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

fn http_session() -> Option<Http> {
    unsafe {
        let session = Http::new(WinHttpOpen(
            w!("Still"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ))?;
        WinHttpSetTimeouts(session.0, 1800, 2200, 2200, 2200).ok()?;
        WinHttpSetOption(
            Some(session.0),
            WINHTTP_OPTION_MAX_HTTP_AUTOMATIC_REDIRECTS,
            Some(&3u32.to_ne_bytes()),
        )
        .ok()?;
        Some(session)
    }
}

fn fetch_icon(session: &Http, origin: &str) -> Option<Pixels> {
    let site = web_url(origin)?;
    let host = wide(site.host_str()?);
    let started = Instant::now();
    unsafe {
        let connection = Http::new(WinHttpConnect(
            session.0,
            PCWSTR(host.as_ptr()),
            site.port_or_known_default()?,
            0,
        ))?;
        let request = Http::new(WinHttpOpenRequest(
            connection.0,
            w!("GET"),
            w!("/favicon.ico"),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            if site.scheme() == "https" {
                WINHTTP_FLAG_SECURE
            } else {
                WINHTTP_OPEN_REQUEST_FLAGS(0)
            },
        ))?;
        let disabled = WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION;
        WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(&disabled.to_ne_bytes()),
        )
        .ok()?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0).ok()?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).ok()?;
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
        .ok()?;
        if status != 200 {
            return None;
        }
        let mut input = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let mut read = 0;
            WinHttpReadData(
                request.0,
                chunk.as_mut_ptr().cast(),
                chunk.len() as u32,
                &mut read,
            )
            .ok()?;
            if read == 0 {
                return decode(&input);
            }
            if input.len() + read as usize > INPUT_LIMIT
                || started.elapsed() > Duration::from_secs(5)
            {
                return None;
            }
            input.extend_from_slice(&chunk[..read as usize]);
            if input.len() >= 8 && !supported_image(&input) {
                return None;
            }
        }
    }
}

fn supported_image(data: &[u8]) -> bool {
    data.starts_with(b"\x89PNG\r\n\x1a\n") || data.starts_with(&[0, 0, 1, 0])
}

pub fn read_stream(stream: &IStream) -> Option<Pixels> {
    let mut input = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let mut read = 0;
        unsafe {
            stream
                .Read(
                    chunk.as_mut_ptr().cast(),
                    chunk.len() as u32,
                    Some(&mut read),
                )
                .ok()
                .ok()?;
        }
        if read == 0 {
            return decode(&input);
        }
        if input.len() + read as usize > INPUT_LIMIT {
            return None;
        }
        input.extend_from_slice(&chunk[..read as usize]);
    }
}

pub(super) fn decode(data: &[u8]) -> Option<Pixels> {
    if !supported_image(data) {
        return None;
    }
    unsafe {
        let stream = SHCreateMemStream(Some(data))?;
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .ok()?;
        let (frame, width, height) = (0..decoder.GetFrameCount().ok()?.min(32))
            .filter_map(|index| {
                let frame = decoder.GetFrame(index).ok()?;
                let (mut width, mut height) = (0, 0);
                frame.GetSize(&mut width, &mut height).ok()?;
                let valid = |side: u32| (1..=512).contains(&side);
                (valid(width) && valid(height)).then_some((frame, width, height))
            })
            .min_by_key(|(_, width, height)| (*width.max(height)).abs_diff(SIDE as u32))?;
        let format = factory.CreateFormatConverter().ok()?;
        format
            .Initialize(
                &frame,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        let fit = |value: u32| (value * SIDE as u32 / width.max(height)).max(1);
        let (width, height) = (fit(width), fit(height));
        let scaler = factory.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(&format, width, height, WICBitmapInterpolationModeFant)
            .ok()?;
        let mut input = [0; BYTES];
        let width = width as usize;
        let height = height as usize;
        let stride = width * 4;
        scaler
            .CopyPixels(
                std::ptr::null(),
                stride as u32,
                &mut input[..stride * height],
            )
            .ok()?;
        let mut pixels = Box::new([0; BYTES]);
        for (y, line) in input[..stride * height].chunks_exact(stride).enumerate() {
            let offset = ((y + (SIDE - height) / 2) * SIDE + (SIDE - width) / 2) * 4;
            pixels[offset..offset + stride].copy_from_slice(line);
        }
        Some(pixels)
    }
}
