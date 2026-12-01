use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine;
use ring::digest;
use serde::Deserialize;
use tempfile::TempDir;
use url::Url;
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::Security::Cryptography::*;
use windows::core::{PCWSTR, w};

use super::favicon::Http;
use super::wide;

const CRX_LIMIT: u64 = 128 * 1024 * 1024;
const EXTRACT_LIMIT: u64 = 256 * 1024 * 1024;
const JSON_LIMIT: u64 = 1024 * 1024;
// Chromium's production Chrome Web Store publisher key (SHA-256 of its DER SPKI).
const PUBLISHER: [u8; 32] = [
    0x61, 0xf7, 0xf2, 0xa6, 0xbf, 0xcf, 0x74, 0xcd, 0x0b, 0xc1, 0xfe, 0x24, 0x97, 0xcc, 0x9b, 0x04,
    0x25, 0x4c, 0x65, 0x8f, 0x79, 0xf2, 0x14, 0x53, 0x92, 0x86, 0x7e, 0xa8, 0x36, 0x63, 0x67, 0xcf,
];

#[derive(Deserialize)]
pub struct Manifest {
    pub name: String,
    pub version: String,
    pub manifest_version: u32,
    pub default_locale: Option<String>,
    pub options_page: Option<String>,
    pub options_ui: Option<Options>,
    pub action: Option<Toolbar>,
    pub browser_action: Option<Toolbar>,
    pub sandbox: Option<Sandbox>,
    #[serde(default)]
    pub icons: BTreeMap<String, String>,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub host_permissions: Vec<String>,
    #[serde(default)]
    pub optional_permissions: Vec<String>,
    #[serde(default)]
    pub optional_host_permissions: Vec<String>,
    #[serde(default)]
    pub content_scripts: Vec<ContentScript>,
}

#[derive(Deserialize)]
pub struct Options {
    pub page: String,
}

#[derive(Deserialize)]
pub struct Toolbar {
    pub default_popup: Option<String>,
    pub default_icon: Option<Icon>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum Icon {
    Path(String),
    Sizes(BTreeMap<String, String>),
}

#[derive(Deserialize)]
pub struct ContentScript {
    pub matches: Vec<String>,
}

#[derive(Deserialize)]
pub struct Sandbox {
    pub pages: Vec<String>,
}

impl Manifest {
    pub fn load(directory: &Path) -> Result<Self, String> {
        read_json(&directory.join("manifest.json"))
    }

    pub fn icon(&self) -> Option<PathBuf> {
        let closest = |icons: &BTreeMap<String, String>| {
            icons
                .iter()
                .filter_map(|(size, path)| Some((size.parse::<u32>().ok()?.abs_diff(24), path)))
                .min_by_key(|(distance, _)| *distance)
                .and_then(|(_, path)| safe_path(path.trim_start_matches('/')))
        };
        self.action
            .as_ref()
            .or(self.browser_action.as_ref())
            .and_then(|action| match action.default_icon.as_ref()? {
                Icon::Path(path) => safe_path(path.trim_start_matches('/')),
                Icon::Sizes(icons) => closest(icons),
            })
            .or_else(|| closest(&self.icons))
    }

    pub fn popup(&self) -> Option<&str> {
        self.action
            .as_ref()
            .or(self.browser_action.as_ref())?
            .default_popup
            .as_deref()
    }

    pub fn launch(&self) -> Option<(&str, bool)> {
        if let Some(popup) = self.popup() {
            return Some((popup, true));
        }
        self.action.as_ref()?;
        let [page] = self.sandbox.as_ref()?.pages.as_slice() else {
            return None;
        };
        Some((page, false))
    }

    pub fn options(&self) -> Option<&str> {
        self.options_ui
            .as_ref()
            .map(|options| options.page.as_str())
            .or(self.options_page.as_deref())
    }
}

pub struct Prepared {
    pub id: String,
    folder: TempDir,
    manifest: Manifest,
    removed_background: bool,
}

impl Prepared {
    pub fn review(&self) -> String {
        let mut access = self.manifest.permissions.clone();
        access.extend(self.manifest.host_permissions.iter().cloned());
        for script in &self.manifest.content_scripts {
            access.extend(script.matches.iter().cloned());
        }
        access.sort_unstable();
        access.dedup();
        let mut review = format!(
            "Install {} {} from the Chrome Web Store?\n\nRequested access\n",
            display(&self.manifest.name, 160),
            display(&self.manifest.version, 40)
        );
        if access.is_empty() {
            review.push_str("No permissions declared at install.\n");
        }
        for permission in &access {
            review.push_str(&format!("• {}\n", display(permission, 150)));
        }
        let mut optional = self
            .manifest
            .optional_permissions
            .iter()
            .chain(&self.manifest.optional_host_permissions)
            .collect::<Vec<_>>();
        optional.sort_unstable();
        optional.dedup();
        if !optional.is_empty() {
            review.push_str("\nAccess the extension can request later\n");
            for permission in optional {
                review.push_str(&format!("• {}\n", display(permission, 150)));
            }
        }
        if self.removed_background {
            review.push_str(
                "\nStill removed the permission to keep the browser running after it closes.",
            );
        }
        review.replace('\n', "\r\n")
    }

    pub fn commit(self, profile: &Path) -> Result<PathBuf, String> {
        let destination = directory(profile, &self.id).ok_or("Invalid extension ID.")?;
        if destination.exists() {
            return Err("This package is already stored. Remove the installed extension before installing it again.".into());
        }
        fs::rename(self.folder.path(), &destination).map_err(error)?;
        Ok(destination)
    }
}

fn display(input: &str, limit: usize) -> String {
    input
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(limit)
        .collect()
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(error)?
        .take(JSON_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    if bytes.len() as u64 > JSON_LIMIT {
        return Err("Extension metadata is too large.".into());
    }
    serde_json::from_slice(&bytes).map_err(error)
}

pub fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| (b'a'..=b'p').contains(&byte))
}

pub fn store_id(link: &str) -> Result<String, String> {
    let invalid = || "Paste a Chrome Web Store extension link.".to_owned();
    let url = Url::parse(link.trim()).map_err(|_| invalid())?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid());
    }
    let prefix = match url.host_str() {
        Some("chromewebstore.google.com") => "/detail/",
        Some("chrome.google.com") => "/webstore/detail/",
        _ => return Err(invalid()),
    };
    let path = url.path().strip_prefix(prefix).ok_or_else(invalid)?;
    let id = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|id| valid_id(id))
        .ok_or_else(invalid)?;
    Ok(id.to_owned())
}

pub fn install_navigation(current: &str, requested: &Url) -> Option<String> {
    if !requested
        .query_pairs()
        .any(|(key, _)| key == "__still_install")
    {
        return None;
    }
    let id = store_id(current).ok()?;
    let mut expected = Url::parse(current).ok()?;
    // Match the URL produced by the listing click, including the listing ID and origin.
    let pairs = expected.query_pairs().into_owned().collect::<Vec<_>>();
    expected
        .query_pairs_mut()
        .clear()
        .extend_pairs(pairs)
        .append_pair("__still_install", "1");
    (&expected == requested).then_some(id)
}

pub fn directory(profile: &Path, id: &str) -> Option<PathBuf> {
    valid_id(id).then(|| profile.join("StoreExtensions").join(id))
}

pub fn download(profile: &Path, id: String, version: &str) -> Result<Prepared, String> {
    let root = profile.join("StoreExtensions");
    fs::create_dir_all(&root).map_err(error)?;
    let mut file = tempfile::tempfile_in(&root).map_err(error)?;
    fetch(&id, version, &mut file)?;
    prepare(profile, id, BufReader::new(file))
}

fn prepare(profile: &Path, id: String, mut archive: impl Read + Seek) -> Result<Prepared, String> {
    let (key, offset) = verify(&mut archive, &id)
        .ok_or("The CRX3 signature or Chrome Web Store identity could not be verified.")?;
    let root = profile.join("StoreExtensions");
    fs::create_dir_all(&root).map_err(error)?;
    let folder = tempfile::Builder::new()
        .prefix("pending-")
        .tempdir_in(root)
        .map_err(error)?;
    unpack(archive, offset, folder.path())?;
    let path = folder.path().join("manifest.json");
    let mut data: serde_json::Value = read_json(&path)?;
    let Some(object) = data.as_object_mut() else {
        return Err("Invalid extension manifest.".into());
    };
    object.insert(
        "key".into(),
        serde_json::Value::String(base64::engine::general_purpose::STANDARD.encode(key)),
    );
    let mut removed_background = false;
    for field in ["permissions", "optional_permissions"] {
        if let Some(permissions) = object
            .get_mut(field)
            .and_then(serde_json::Value::as_array_mut)
        {
            let count = permissions.len();
            permissions.retain(|name| name.as_str() != Some("background"));
            removed_background |= count != permissions.len();
        }
    }
    let mut manifest: Manifest = serde_json::from_value(data.clone()).map_err(error)?;
    if manifest.manifest_version != 3 {
        return Err("Web Store installs in Still require a Manifest V3 extension.".into());
    }
    if let (Some(message), Some(locale)) = (
        manifest
            .name
            .strip_prefix("__MSG_")
            .and_then(|name| name.strip_suffix("__")),
        manifest.default_locale.as_deref(),
    ) && locale
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && let Ok(messages) = read_json::<serde_json::Value>(
            &folder
                .path()
                .join("_locales")
                .join(locale)
                .join("messages.json"),
        )
        && let Some(name) = messages
            .as_object()
            .and_then(|entries| {
                entries
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(message))
            })
            .and_then(|(_, entry)| entry.get("message"))
            .and_then(serde_json::Value::as_str)
    {
        manifest.name = name.to_owned();
    }
    fs::write(&path, serde_json::to_vec(&data).map_err(error)?).map_err(error)?;
    Ok(Prepared {
        id,
        folder,
        manifest,
        removed_background,
    })
}

fn unpack(reader: impl Read + Seek, offset: u64, dest: &Path) -> Result<(), String> {
    let config = zip::read::Config {
        archive_offset: zip::read::ArchiveOffset::Known(offset),
    };
    let mut archive = zip::ZipArchive::with_config(config, reader).map_err(error)?;
    if archive.len() > 12_000 {
        return Err("The extension contains too many files.".into());
    }
    let mut total = 0;
    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(error)?;
        if entry.name().starts_with("_metadata/") || entry.is_dir() {
            continue;
        }
        let path = safe_path(entry.name()).ok_or("The extension contains an invalid file path.")?;
        if entry.is_symlink() || entry.size() > EXTRACT_LIMIT - total {
            return Err(
                "The extension exceeds the extraction limit or contains a symbolic link.".into(),
            );
        }
        let path = dest.join(path);
        fs::create_dir_all(path.parent().ok_or("Missing package directory.")?).map_err(error)?;
        let mut output = File::create_new(path).map_err(error)?;
        let count = entry.size();
        let copied = io::copy(&mut entry.take(count + 1), &mut output).map_err(error)?;
        if copied != count {
            return Err("The extension archive has an incorrect file size.".into());
        }
        total += copied;
    }
    Ok(())
}

fn safe_path(name: &str) -> Option<PathBuf> {
    let mut result = PathBuf::new();
    for part in name.split('/') {
        let basename = part
            .split('.')
            .next()?
            .trim_end_matches(' ')
            .to_ascii_uppercase();
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.ends_with([' ', '.'])
            || part
                .chars()
                .any(|c| c.is_control() || "\\:<>\"|?*".contains(c))
            || matches!(
                basename.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            || ["COM", "LPT"].iter().any(|prefix| {
                basename.strip_prefix(prefix).is_some_and(|suffix| {
                    matches!(
                        suffix,
                        "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                })
            })
        {
            return None;
        }
        result.push(part);
    }
    Some(result)
}

pub fn page_url(id: &str, page: &str) -> Option<String> {
    if !valid_id(id) || page.is_empty() || page.contains('\\') || page.chars().any(char::is_control)
    {
        return None;
    }
    let origin = Url::parse(&format!("chrome-extension://{id}/")).ok()?;
    let url = origin.join(page).ok()?;
    (url.scheme() == origin.scheme()
        && url.host_str() == Some(id)
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none())
    .then(|| url.into())
}

fn verify(reader: &mut (impl Read + Seek), id: &str) -> Option<(Vec<u8>, u64)> {
    reader.seek(SeekFrom::Start(0)).ok()?;
    let mut prefix = [0; 12];
    reader.read_exact(&mut prefix).ok()?;
    if &prefix[..8] != b"Cr24\x03\0\0\0" || !valid_id(id) {
        return None;
    }
    let size = u32::from_le_bytes(prefix[8..].try_into().ok()?) as usize;
    if size > 128 * 1024 {
        return None;
    }
    let mut header = vec![0; size];
    reader.read_exact(&mut header).ok()?;
    let fields = fields(&header)?;
    let signed = unique(&fields, 10_000)?;
    let signed_fields = self::fields(signed)?;
    let declared = unique(&signed_fields, 1)?;
    if declared.len() != 16
        || id.as_bytes().iter().copied().ne(declared
            .iter()
            .flat_map(|b| [b'a' + (b >> 4), b'a' + (b & 15)]))
    {
        return None;
    }
    let mut digest = digest::Context::new(&digest::SHA256);
    digest.update(b"CRX3 SignedData\0");
    digest.update(&(signed.len() as u32).to_le_bytes());
    digest.update(signed);
    let mut chunk = [0; 32 * 1024];
    let mut length = (12 + size) as u64;
    loop {
        let count = reader.read(&mut chunk).ok()?;
        if count == 0 {
            break;
        }
        length += count as u64;
        if length > CRX_LIMIT {
            return None;
        }
        digest.update(&chunk[..count]);
    }
    let message_hash = digest.finish();
    let mut developer = None;
    let mut publisher = false;
    for (kind, proof) in fields.into_iter().filter(|(kind, _)| matches!(kind, 2 | 3)) {
        let proof = self::fields(proof)?;
        let key = unique(&proof, 1)?;
        let sign = unique(&proof, 2)?;
        let hash = digest::digest(&digest::SHA256, key);
        let is_publisher = hash.as_ref() == PUBLISHER;
        let is_developer = &hash.as_ref()[..16] == declared;
        if !is_publisher && !is_developer {
            continue;
        }
        verify_signature(kind, key, sign, message_hash.as_ref())?;
        if is_publisher {
            publisher = true;
        }
        if is_developer {
            developer = Some(key);
        }
    }
    if !publisher {
        return None;
    }
    Some((developer?.to_vec(), (12 + size) as u64))
}

fn verify_signature(kind: u64, key: &[u8], signature: &[u8], hash: &[u8]) -> Option<()> {
    let mut decoded: *mut CERT_PUBLIC_KEY_INFO = std::ptr::null_mut();
    let mut size = 0;
    unsafe {
        CryptDecodeObjectEx(
            X509_ASN_ENCODING,
            X509_PUBLIC_KEY_INFO,
            key,
            CRYPT_DECODE_ALLOC_FLAG,
            None,
            Some((&raw mut decoded).cast()),
            &mut size,
        )
        .ok()?;
        let mut cng = BCRYPT_KEY_HANDLE::default();
        let imported = CryptImportPublicKeyInfoEx2(
            X509_ASN_ENCODING,
            decoded,
            CRYPT_IMPORT_PUBLIC_KEY_FLAGS(0),
            None,
            &mut cng,
        );
        let _ = LocalFree(Some(HLOCAL(decoded.cast())));
        imported.ok()?;
        let cng = PublicKey(cng);
        // The pinned publisher signature authenticates the full archive and ID,
        // including for listings that still have a legacy RSA developer key.
        let status = if kind == 2 {
            let padding = BCRYPT_PKCS1_PADDING_INFO {
                pszAlgId: BCRYPT_SHA256_ALGORITHM,
            };
            BCryptVerifySignature(
                cng.0,
                Some((&raw const padding).cast()),
                hash,
                signature,
                BCRYPT_PAD_PKCS1,
            )
        } else {
            let raw = p256_signature(signature)?;
            BCryptVerifySignature(cng.0, None, hash, &raw, BCRYPT_FLAGS(0))
        };
        (status.0 == 0).then_some(())
    }
}

struct PublicKey(BCRYPT_KEY_HANDLE);

impl Drop for PublicKey {
    fn drop(&mut self) {
        let _ = unsafe { BCryptDestroyKey(self.0) };
    }
}

fn fields(mut bytes: &[u8]) -> Option<Vec<(u64, &[u8])>> {
    let mut result = Vec::new();
    while !bytes.is_empty() {
        if result.len() == 64 {
            return None;
        }
        let tag = varint(&mut bytes)?;
        if tag & 7 != 2 || tag >> 3 == 0 {
            return None;
        }
        let length = usize::try_from(varint(&mut bytes)?).ok()?;
        let (field, rest) = bytes.split_at_checked(length)?;
        bytes = rest;
        result.push((tag >> 3, field));
    }
    Some(result)
}

fn unique<'a>(fields: &[(u64, &'a [u8])], tag: u64) -> Option<&'a [u8]> {
    let mut matching = fields.iter().filter(|(field, _)| *field == tag);
    let bytes = matching.next()?.1;
    matching.next().is_none().then_some(bytes)
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 127) << shift;
        if byte < 128 {
            return Some(value);
        }
    }
    None
}

fn p256_signature(mut bytes: &[u8]) -> Option<[u8; 64]> {
    let mut sequence = der(&mut bytes, 0x30)?;
    if !bytes.is_empty() {
        return None;
    }
    let mut signature = [0; 64];
    for output in signature.as_chunks_mut::<32>().0 {
        let n = der(&mut sequence, 2)?;
        if n.first()? & 0x80 != 0 {
            return None;
        }
        let n = if n.len() > 1 && n[0] == 0 {
            (n[1] & 0x80 != 0).then_some(&n[1..])?
        } else {
            n
        };
        let start = 32usize.checked_sub(n.len())?;
        output[start..].copy_from_slice(n);
    }
    sequence.is_empty().then_some(signature)
}

fn der<'a>(input: &mut &'a [u8], tag: u8) -> Option<&'a [u8]> {
    let (&first, rest) = input.strip_prefix(&[tag])?.split_first()?;
    let (length, rest) = if first < 128 {
        (first as usize, rest)
    } else {
        let n = (first & 127) as usize;
        if !(1..=4).contains(&n) {
            return None;
        }
        let (bytes, rest) = rest.split_at_checked(n)?;
        (
            bytes
                .iter()
                .fold(0usize, |length, byte| (length << 8) | usize::from(*byte)),
            rest,
        )
    };
    let (value, rest) = rest.split_at_checked(length)?;
    *input = rest;
    Some(value)
}

fn fetch(id: &str, version: &str, mut package: impl Write) -> Result<(), String> {
    if !valid_id(id) || !version.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return Err("Invalid extension download parameters.".into());
    }
    let route = wide(&format!(
        "/service/update2/crx?response=redirect&prodversion={version}&acceptformat=crx3&x=id%3D{id}%26uc"
    ));
    let started = Instant::now();
    unsafe {
        let handle =
            |raw| Http::new(raw).ok_or_else(|| windows::core::Error::from_thread().to_string());
        let session = handle(WinHttpOpen(
            w!("Still"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ))?;
        WinHttpSetTimeouts(session.0, 6000, 6000, 6000, 10000).map_err(error)?;
        let connection = handle(WinHttpConnect(session.0, w!("clients2.google.com"), 443, 0))?;
        let request = handle(WinHttpOpenRequest(
            connection.0,
            w!("GET"),
            PCWSTR(route.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        let disabled = WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION;
        WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(&disabled.to_ne_bytes()),
        )
        .map_err(error)?;
        WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP.to_ne_bytes()),
        )
        .map_err(error)?;
        WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_MAX_HTTP_AUTOMATIC_REDIRECTS,
            Some(&3u32.to_ne_bytes()),
        )
        .map_err(error)?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0).map_err(error)?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(error)?;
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
        .map_err(error)?;
        if status != 200 {
            return Err(format!("The Chrome Web Store returned HTTP {status}."));
        }
        let mut length = 0;
        let mut chunk = [0u8; 16 * 1024];
        loop {
            let mut count = 0;
            WinHttpReadData(
                request.0,
                chunk.as_mut_ptr().cast(),
                chunk.len() as u32,
                &mut count,
            )
            .map_err(error)?;
            if count == 0 {
                return Ok(());
            }
            length += u64::from(count);
            if length > CRX_LIMIT {
                return Err("This extension exceeds Still's 128 MiB download limit.".into());
            }
            if started.elapsed() > Duration::from_secs(120) {
                return Err("The extension download timed out. Try again.".into());
            }
            package.write_all(&chunk[..count as usize]).map_err(error)?;
        }
    }
}

fn error(error: impl std::fmt::Display) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn accepts_listings_and_limits_popup_pages_to_the_same_extension() {
        let id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let link = format!("https://chromewebstore.google.com/detail/test-extension/{id}?hl=en");
        assert_eq!(store_id(&link).as_deref(), Ok(id));
        assert!(store_id(&link.replace("google.com", "google.com.example.com")).is_err());
        assert!(store_id(&link.replace("https:", "http:")).is_err());
        let requested = Url::parse(&format!("{link}&__still_install=1")).unwrap();
        assert_eq!(install_navigation(&link, &requested).as_deref(), Some(id));
        assert!(install_navigation("https://example.org", &requested).is_none());
        assert!(
            install_navigation(
                &link.replace(id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                &requested
            )
            .is_none()
        );
        assert!(page_url(id, "popup/index.html").is_some());
        assert!(page_url(id, "https://example.com/popup.html").is_none());
        assert!(page_url(id, "//aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/popup.html").is_none());
    }

    #[test]
    fn rejects_archive_paths_that_can_escape_or_hit_windows_devices() {
        for name in [
            "../escape",
            "icons/../escape",
            "/absolute",
            "D:/absolute",
            "x\\y",
            "NUL .txt",
            "images/LPT¹.png",
        ] {
            assert!(safe_path(name).is_none(), "{name}");
        }
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        archive
            .start_file("../escape", zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(b"out-of-profile").unwrap();
        let bytes = archive.finish().unwrap().into_inner();
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("package");
        fs::create_dir(&target).unwrap();
        assert!(unpack(Cursor::new(bytes), 0, &target).is_err());
        assert!(!root.path().join("escape").exists());
    }

    #[test]
    #[ignore = "requires a signed Chrome Web Store CRX and its extension ID"]
    fn verifies_the_store_signature_and_rejects_tampering() {
        let archive = std::env::var_os("STILL_TEST_STORE_CRX").expect("set STILL_TEST_STORE_CRX");
        let id = std::env::var("STILL_TEST_STORE_ID").expect("set STILL_TEST_STORE_ID");
        let mut bytes = fs::read(archive).unwrap();
        assert!(verify(&mut Cursor::new(&bytes), &id).is_some());
        let mut wrong_id = id.clone();
        wrong_id.replace_range(..1, if id.starts_with('a') { "b" } else { "a" });
        assert!(verify(&mut Cursor::new(&bytes), &wrong_id).is_none());
        *bytes.last_mut().unwrap() ^= 1;
        assert!(verify(&mut Cursor::new(bytes), &id).is_none());
    }

    #[test]
    #[ignore = "requires a Google Translate CRX downloaded from the Chrome Web Store"]
    fn accepts_a_publisher_signed_package_with_a_legacy_developer_identity() {
        let archive = std::env::var_os("STILL_TEST_LEGACY_STORE_CRX")
            .expect("set STILL_TEST_LEGACY_STORE_CRX");
        let mut file = BufReader::new(File::open(archive).unwrap());
        assert!(verify(&mut file, "aapbdbdomjkkjkaonfhkkikfgjllcleb").is_some());
    }

    #[test]
    #[ignore = "requires the signed driving game package from the Chrome Web Store"]
    fn prepares_a_large_signed_package_with_its_declared_launch_page() {
        let archive =
            std::env::var_os("STILL_TEST_LARGE_STORE_CRX").expect("set STILL_TEST_LARGE_STORE_CRX");
        let file = File::open(archive).unwrap();
        assert!(file.metadata().unwrap().len() > 32 * 1024 * 1024);
        let profile = tempfile::tempdir().unwrap();
        let prepared = prepare(
            profile.path(),
            "aomkpefnllinimbhddlfhelelngakbbn".to_owned(),
            BufReader::new(file),
        )
        .unwrap();
        assert_eq!(
            prepared.manifest.launch(),
            Some(("Game_Source/index.html", false))
        );
        assert!(
            prepared
                .folder
                .path()
                .join("Game_Source/index.html")
                .is_file()
        );
    }
}
