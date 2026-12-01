use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::rc::Rc;

use serde::{Deserialize, Serialize};
use url::{Host, Url};

const SCRIPT_LIMIT: usize = 512 * 1024;
const STORE_LIMIT: usize = 8 * 1024 * 1024;
const MAX_SCRIPTS: usize = 64;
const STORE_FILE: &str = "userscripts.json";
pub const DEPENDENCY_LIMIT: usize = 512 * 1024;
pub const DEPENDENCIES_LIMIT: usize = 2 * 1024 * 1024;

pub type Sources = Rc<[Source]>;

#[derive(PartialEq, Eq)]
pub struct Source {
    pub javascript: String,
    pub network: Option<Network>,
}

#[derive(PartialEq, Eq)]
pub struct Network {
    tokens: [String; 2],
    rules: Vec<Rule>,
    hosts: Vec<String>,
}

impl Network {
    pub fn allows_site(&self, token: &str, site: &Url) -> bool {
        if token != self.tokens[0] {
            return false;
        }
        let mut any = false;
        for rule in self.rules.iter().filter(|rule| rule.matcher.matches(site)) {
            if rule.exclude {
                return false;
            }
            any = true;
        }
        any
    }

    pub fn reply_token(&self) -> &str {
        &self.tokens[1]
    }

    pub fn allows(&self, token: &str, site: &Url, target: &Url) -> bool {
        if !self.allows_site(token, site)
            || target.scheme() != "https"
            || target.port().is_some()
            || !target.username().is_empty()
            || target.password().is_some()
            || !matches!(target.host(), Some(Host::Domain(_)))
        {
            return false;
        }
        let Some(host) = target.host_str() else {
            return false;
        };
        self.hosts.iter().any(|allowed| host_matches(host, allowed))
    }
}

#[derive(Default)]
pub struct Store {
    scripts: Vec<Script>,
    sources: Sources,
}

#[derive(Clone, Serialize, Deserialize)]
struct SavedScript {
    enabled: bool,
    source: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    dependencies: Vec<String>,
}

struct Script {
    saved: SavedScript,
    metadata: Metadata,
}

#[derive(Default)]
struct Metadata {
    name: String,
    namespace: String,
    version: String,
    description: String,
    run_at: RunAt,
    rules: Vec<Rule>,
    requires: Vec<String>,
    connect: Vec<String>,
    xhr: bool,
}

#[derive(Default)]
enum RunAt {
    Start,
    End,
    #[default]
    Idle,
}

#[derive(Clone, PartialEq, Eq)]
struct Rule {
    pattern: String,
    matcher: Matcher,
    exclude: bool,
}

#[derive(Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Matcher {
    Glob {
        parts: Vec<String>,
    },
    Match {
        scheme: String,
        host: String,
        subdomains: bool,
        path: Vec<String>,
    },
}

#[derive(Clone, PartialEq, Eq)]
pub struct ScriptKey {
    name: String,
    namespace: String,
}

impl Store {
    pub fn read(directory: &Path) -> io::Result<Self> {
        let document = match read_bytes(&directory.join(STORE_FILE), STORE_LIMIT) {
            Ok(document) => document,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let saved = serde_json::from_slice(&document).map_err(invalid)?;
        Self::from_saved(saved)
    }

    fn from_saved(saved: Vec<SavedScript>) -> io::Result<Self> {
        if saved.len() > MAX_SCRIPTS {
            return Err(invalid("A profile can have up to 64 userscripts."));
        }
        let mut scripts = Vec::with_capacity(saved.len());
        for saved in saved {
            let metadata = Metadata::parse(&saved.source)?;
            if saved.enabled || !saved.dependencies.is_empty() {
                validate_dependencies(&metadata.requires, &saved.dependencies)?;
            }
            scripts.push(Script { saved, metadata });
        }
        let sources = scripts
            .iter()
            .filter(|script| script.saved.enabled)
            .map(Script::javascript)
            .collect::<io::Result<Vec<_>>>()?
            .into();
        Ok(Self { scripts, sources })
    }

    pub fn sources(&self) -> Sources {
        Rc::clone(&self.sources)
    }

    pub fn entries(&self) -> impl Iterator<Item = (ScriptKey, &str, bool)> {
        self.scripts.iter().map(|script| {
            let metadata = &script.metadata;
            (
                ScriptKey {
                    name: metadata.name.clone(),
                    namespace: metadata.namespace.clone(),
                },
                metadata.name.as_str(),
                script.saved.enabled,
            )
        })
    }

    pub fn script(&self, key: &ScriptKey) -> Option<(&str, bool)> {
        let script = &self.scripts[self.index(key)?].saved;
        Some((&script.source, script.enabled))
    }

    pub fn details(&self, key: &ScriptKey) -> Option<String> {
        let metadata = &self.scripts[self.index(key)?].metadata;
        let mut details = format!(
            "{} {}\n{}",
            metadata.name, metadata.version, metadata.description
        );
        for rule in &metadata.rules {
            let label = if rule.exclude { "Skip" } else { "Run on" };
            details.push_str(&format!("\n{label}  {}", rule.pattern));
        }
        for url in &metadata.requires {
            details.push_str(&format!("\nLoad library  {url}"));
        }
        for host in &metadata.connect {
            details.push_str(&format!("\nRequest host  {host}"));
        }
        Some(details)
    }

    pub fn activation(&self, key: &ScriptKey) -> Option<(Option<String>, Vec<String>)> {
        let script = &self.scripts[self.index(key)?];
        let metadata = &script.metadata;
        let review = if !metadata.requires.is_empty() || metadata.xhr {
            self.details(key)
        } else {
            None
        };
        let mut missing = Vec::new();
        if script.saved.dependencies.len() != metadata.requires.len() {
            missing.clone_from(&metadata.requires);
        }
        Some((review, missing))
    }

    pub fn import(&mut self, directory: &Path, path: &Path) -> io::Result<ScriptKey> {
        let source = String::from_utf8(read_bytes(path, SCRIPT_LIMIT)?).map_err(invalid)?;
        let metadata = Metadata::parse(&source)?;
        let key = ScriptKey {
            name: metadata.name,
            namespace: metadata.namespace,
        };
        let mut saved = self.snapshot();
        let script = SavedScript {
            enabled: false,
            source,
            dependencies: Vec::new(),
        };
        if let Some(index) = self.index(&key) {
            saved[index] = script;
        } else {
            saved.push(script);
        }
        self.save(directory, saved)?;
        Ok(key)
    }

    pub fn edit(
        &mut self,
        directory: &Path,
        original: Option<&ScriptKey>,
        source: String,
    ) -> io::Result<ScriptKey> {
        let metadata = Metadata::parse(&source)?;
        let key = ScriptKey {
            name: metadata.name.clone(),
            namespace: metadata.namespace.clone(),
        };
        if original != Some(&key) && self.index(&key).is_some() {
            return Err(invalid(
                "A userscript with that name and namespace already exists.",
            ));
        }
        let mut saved = self.snapshot();
        if let Some(original) = original {
            let index = self
                .index(original)
                .ok_or_else(|| invalid("This userscript was removed."))?;
            let before = &self.scripts[index].metadata;
            if before.requires != metadata.requires {
                saved[index].dependencies.clear();
                saved[index].enabled = false;
            }
            if (before.xhr || metadata.xhr || !metadata.requires.is_empty())
                && (before.rules != metadata.rules
                    || before.xhr != metadata.xhr
                    || before.connect != metadata.connect)
            {
                saved[index].enabled = false;
            }
            saved[index].source = source;
        } else {
            saved.push(SavedScript {
                enabled: false,
                source,
                dependencies: Vec::new(),
            });
        }
        self.save(directory, saved)?;
        Ok(key)
    }

    pub fn set_enabled(
        &mut self,
        directory: &Path,
        key: &ScriptKey,
        enabled: bool,
        downloaded: Option<(Vec<String>, Vec<String>)>,
    ) -> io::Result<()> {
        let index = self
            .index(key)
            .ok_or_else(|| invalid("This userscript was removed."))?;
        let mut saved = self.snapshot();
        if let Some((urls, dependencies)) = downloaded {
            if urls != self.scripts[index].metadata.requires {
                return Err(invalid(
                    "The script changed. Enable it again to download its libraries.",
                ));
            }
            validate_dependencies(&urls, &dependencies)?;
            saved[index].dependencies = dependencies;
        }
        saved[index].enabled = enabled;
        self.save(directory, saved)
    }

    pub fn remove(&mut self, directory: &Path, key: &ScriptKey) -> io::Result<()> {
        let index = self
            .index(key)
            .ok_or_else(|| invalid("This userscript was removed."))?;
        let mut saved = self.snapshot();
        saved.remove(index);
        self.save(directory, saved)
    }

    fn index(&self, key: &ScriptKey) -> Option<usize> {
        self.scripts.iter().position(|script| {
            script.metadata.name == key.name && script.metadata.namespace == key.namespace
        })
    }

    fn snapshot(&self) -> Vec<SavedScript> {
        self.scripts
            .iter()
            .map(|script| script.saved.clone())
            .collect()
    }

    fn save(&mut self, directory: &Path, saved: Vec<SavedScript>) -> io::Result<()> {
        let document = serde_json::to_vec(&saved).map_err(invalid)?;
        if document.len() > STORE_LIMIT {
            return Err(invalid("The userscript collection is too large."));
        }
        let mut next = Self::from_saved(saved)?;
        if next.sources == self.sources {
            next.sources = self.sources();
        }
        let path = directory.join(STORE_FILE);
        let temporary = path.with_extension("json.tmp");
        let mut file = File::create(&temporary)?;
        file.write_all(&document)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temporary, path)?;
        *self = next;
        Ok(())
    }
}

impl Metadata {
    fn parse(source: &str) -> io::Result<Self> {
        if source.len() > SCRIPT_LIMIT || source.contains('\0') {
            return Err(invalid("Choose a UTF-8 userscript under 512 KiB."));
        }
        let mut lines = source.trim_start_matches('\u{feff}').lines();
        if !lines.any(|line| line.trim() == "// ==UserScript==") {
            return Err(invalid(
                "The file needs a // ==UserScript== metadata block.",
            ));
        }
        let mut metadata = Self::default();
        for line in lines.by_ref().take(128) {
            if line.trim() == "// ==/UserScript==" {
                if metadata.name.is_empty() || !metadata.rules.iter().any(|rule| !rule.exclude) {
                    return Err(invalid(
                        "A userscript needs @name and at least one @match or @include rule.",
                    ));
                }
                if metadata.xhr {
                    if metadata.connect.is_empty() {
                        metadata.connect.push("self".to_owned());
                    }
                    for host in &mut metadata.connect {
                        if !matches!(host.as_str(), "self" | "*") {
                            *host = Host::parse(host)
                                .map_err(|_| invalid("Use a hostname, self, or * for @connect."))?
                                .to_string();
                        }
                    }
                } else {
                    metadata.connect.clear();
                }
                return Ok(metadata);
            }
            let Some(line) = line.trim().strip_prefix("//") else {
                continue;
            };
            let Some(line) = line.trim_start().strip_prefix('@') else {
                continue;
            };
            let (key, value) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            let value = value.trim();
            match key {
                "name" => metadata.name = value.chars().take(160).collect(),
                "namespace" => metadata.namespace = value.to_owned(),
                "version" => metadata.version = value.chars().take(80).collect(),
                "description" => metadata.description = value.chars().take(240).collect(),
                "run-at" => {
                    metadata.run_at = match value {
                        "document-start" => RunAt::Start,
                        "document-end" => RunAt::End,
                        "document-idle" => RunAt::Idle,
                        _ => return Err(invalid(format!("Unsupported @run-at value: {value}"))),
                    }
                }
                "match" | "exclude-match" | "include" | "exclude" => {
                    if value.len() > 2048 {
                        return Err(invalid("A userscript URL rule is too long."));
                    }
                    let matcher = if matches!(key, "include" | "exclude") {
                        if value.is_empty() || (value.starts_with('/') && value.ends_with('/')) {
                            return Err(invalid("Use a wildcard URL for @include and @exclude."));
                        }
                        Matcher::Glob { parts: glob(value) }
                    } else {
                        match_pattern(value)?
                    };
                    metadata.rules.push(Rule {
                        pattern: value.into(),
                        matcher,
                        exclude: key.starts_with("exclude"),
                    });
                }
                "grant"
                    if !matches!(
                        value,
                        "none"
                            | "GM_addStyle"
                            | "GM.addStyle"
                            | "GM_log"
                            | "GM_info"
                            | "GM.info"
                            | "GM_xmlhttpRequest"
                            | "unsafeWindow"
                    ) =>
                {
                    return Err(invalid(format!(
                        "This script requires an unsupported API: {value}"
                    )));
                }
                "grant" if value == "GM_xmlhttpRequest" => metadata.xhr = true,
                "require" => {
                    if metadata.requires.len() >= 8 {
                        return Err(invalid(
                            "A userscript can declare up to eight @require libraries.",
                        ));
                    }
                    metadata.requires.push(dependency_url(value)?.into());
                }
                "connect" => {
                    metadata.connect.push(value.to_ascii_lowercase());
                }
                "resource" | "sandbox" | "run-in" | "webRequest" => {
                    return Err(invalid(format!(
                        "This script requires unsupported metadata: @{key}"
                    )));
                }
                _ => {}
            }
        }
        Err(invalid(
            "The userscript metadata block is missing its closing line or is too long.",
        ))
    }
}

impl Script {
    fn javascript(&self) -> io::Result<Source> {
        let metadata = &self.metadata;
        let hosts: Vec<String> = metadata
            .connect
            .iter()
            .filter(|host| {
                metadata.xhr
                    && matches!(Host::parse(host), Ok(Host::Domain(_)))
                    && host.trim_end_matches('.').contains('.')
                    && !host.trim_end_matches('.').ends_with(".localhost")
            })
            .cloned()
            .collect();
        let network = if hosts.is_empty() {
            None
        } else {
            Some(Network {
                tokens: network_tokens(&self.saved.source)?,
                rules: metadata.rules.clone(),
                hosts,
            })
        };
        let rules: Vec<_> = metadata
            .rules
            .iter()
            .map(|rule| (&rule.matcher, rule.exclude))
            .collect();
        let info = serde_json::json!({
            "scriptHandler": "Still", "version": env!("CARGO_PKG_VERSION"),
            "script": { "name": metadata.name, "namespace": metadata.namespace,
                        "version": metadata.version, "description": metadata.description },
        });
        let timing = match metadata.run_at {
            RunAt::Start => "start",
            RunAt::End => "end",
            RunAt::Idle => "idle",
        };
        let rules = serde_json::to_string(&rules).expect("URL rules serialize");
        let mut output = format!(
            "({})({rules}, {info}, '{timing}', ",
            include_str!("userscript_runner.js").trim()
        );
        if metadata.xhr {
            let hosts = serde_json::to_string(&metadata.connect).expect("hostnames serialize");
            let native = serde_json::to_string(
                &network
                    .as_ref()
                    .map(|network| (&network.tokens, &network.hosts)),
            )
            .expect("network scope serializes");
            output.push_str(&format!(
                "() => ({})({hosts}, {native}), ",
                include_str!("userscript_request.js").trim()
            ));
        } else {
            output.push_str("null, ");
        }
        output.push_str(
            "function(GM, GM_info, GM_addStyle, GM_log, unsafeWindow, GM_xmlhttpRequest) {\n",
        );
        if !self.saved.dependencies.is_empty() {
            // Keep UMD exports available to the userscript without replacing the
            // page's globals. Lexical bindings from @require remain in scope.
            output.push_str("const scriptGlobals = Object.create(unsafeWindow);\n(function(globalThis, self) {\n");
        }
        for library in &self.saved.dependencies {
            output.push_str(library);
            output.push_str("\n;\n");
        }
        output.push_str(&self.saved.source);
        if !self.saved.dependencies.is_empty() {
            output.push_str("\n}).call(unsafeWindow, scriptGlobals, scriptGlobals);");
        }
        output.push_str("\n});");
        Ok(Source {
            javascript: output,
            network,
        })
    }
}

#[cfg(windows)]
fn network_tokens(source: &str) -> io::Result<[String; 2]> {
    use base64::Engine;
    use ring::{hmac, rand};
    use std::sync::OnceLock;

    static KEY: OnceLock<Option<hmac::Key>> = OnceLock::new();
    let key = KEY
        .get_or_init(|| hmac::Key::generate(hmac::HMAC_SHA256, &rand::SystemRandom::new()).ok())
        .as_ref()
        .ok_or_else(|| io::Error::other("Couldn't initialize userscript networking."))?;
    Ok([b"request".as_slice(), b"reply".as_slice()].map(|purpose| {
        let mut digest = hmac::Context::with_key(key);
        digest.update(purpose);
        digest.update(source.as_bytes());
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest.sign())
    }))
}

#[cfg(not(windows))]
fn network_tokens(_: &str) -> io::Result<[String; 2]> {
    Err(io::Error::other("Userscript networking requires Windows."))
}

impl Matcher {
    fn matches(&self, url: &Url) -> bool {
        if !matches!(url.scheme(), "http" | "https") {
            return false;
        }
        match self {
            Self::Glob { parts } => glob_matches(url.as_str(), parts),
            Self::Match {
                scheme,
                host,
                subdomains,
                path,
            } => {
                (*scheme == "*" || scheme == url.scheme())
                    && url.host_str().is_some_and(|domain| {
                        *host == "*"
                            || domain == host
                            || (*subdomains && host_matches(domain, host))
                    })
                    && glob_matches(
                        &url[url::Position::BeforePath..url::Position::AfterQuery],
                        path,
                    )
            }
        }
    }
}

fn host_matches(host: &str, allowed: &str) -> bool {
    host == allowed
        || host
            .strip_suffix(allowed)
            .is_some_and(|left| left.ends_with('.'))
}

fn glob_matches(value: &str, parts: &[String]) -> bool {
    match parts {
        [exact] => value == exact,
        [prefix, middle @ .., suffix] => {
            let Some(mut remaining) = value
                .strip_prefix(prefix)
                .and_then(|value| value.strip_suffix(suffix))
            else {
                return false;
            };
            for part in middle {
                if part.is_empty() {
                    continue;
                }
                let Some((_, tail)) = remaining.split_once(part.as_str()) else {
                    return false;
                };
                remaining = tail;
            }
            true
        }
        [] => false,
    }
}

pub fn dependency_url(value: &str) -> io::Result<Url> {
    Url::parse(value)
        .ok()
        .filter(|url| {
            url.scheme() == "https"
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
                && value.len() <= 2048
        })
        .ok_or_else(|| invalid("Use an HTTPS @require URL without credentials or a fragment."))
}

fn validate_dependencies(urls: &[String], downloads: &[String]) -> io::Result<()> {
    if urls.len() != downloads.len() {
        return Err(invalid(
            "Enable this userscript to download its required libraries.",
        ));
    }
    if downloads.iter().map(String::len).sum::<usize>() > DEPENDENCIES_LIMIT
        || downloads.iter().any(|source| {
            source.is_empty() || source.len() > DEPENDENCY_LIMIT || source.contains('\0')
        })
    {
        return Err(invalid(
            "The userscript libraries are empty, invalid, or exceed the size limit.",
        ));
    }
    Ok(())
}

fn match_pattern(value: &str) -> io::Result<Matcher> {
    let malformed = || invalid(format!("Invalid HTTP or HTTPS match pattern: {value}"));
    let value = if value == "<all_urls>" {
        "*://*/*"
    } else {
        value
    };
    let (scheme, rest) = value.split_once("://").ok_or_else(malformed)?;
    if !matches!(scheme, "*" | "http" | "https") {
        return Err(malformed());
    }
    let (host, path) = rest.split_once('/').ok_or_else(malformed)?;
    let (subdomains, host) = host
        .strip_prefix("*.")
        .map_or((false, host), |host| (true, host));
    let host = if host == "*" {
        if subdomains {
            return Err(malformed());
        }
        host.to_owned()
    } else {
        if host.contains(['*', '%', '@', '?', '#', '\\']) {
            return Err(malformed());
        }
        if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
            return Err(malformed());
        }
        let host = Host::parse(host).map_err(|_| malformed())?;
        if subdomains && !matches!(host, Host::Domain(_)) {
            return Err(malformed());
        }
        host.to_string()
    };
    Ok(Matcher::Match {
        scheme: scheme.to_owned(),
        host,
        subdomains,
        path: glob(&format!("/{path}")),
    })
}

fn glob(value: &str) -> Vec<String> {
    value.split('*').map(str::to_owned).collect()
}

fn read_bytes(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(invalid("The selected userscript file is too large."));
    }
    Ok(bytes)
}

fn invalid(message: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn enabling_requires_downloads_and_editing_access_requires_reapproval() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        let url = "https://library.example/required.js";
        let source = format!(
            "// ==UserScript==\n// @name Library test\n// @match https://example.com/*\n// @require {url}\n// @grant GM_xmlhttpRequest\n// @connect api.example\n// ==/UserScript==\nconsole.log(requiredValue);\n"
        );
        let mut store = Store::default();
        let key = store.edit(root, None, source.clone()).unwrap();
        assert!(store.sources().is_empty());
        let (review, missing) = store.activation(&key).unwrap();
        assert!(review.unwrap().contains("api.example"));
        assert_eq!(missing, [url]);
        assert!(store.set_enabled(root, &key, true, None).is_err());
        assert!(!store.script(&key).unwrap().1);
        let library = "const requiredValue = 42;";
        store
            .set_enabled(root, &key, true, Some((missing, vec![library.to_owned()])))
            .unwrap();
        let mut store = Store::read(root).unwrap();
        assert!(store.activation(&key).unwrap().1.is_empty());
        let sources = store.sources();
        assert!(
            sources[0].javascript.find(library).unwrap()
                < sources[0]
                    .javascript
                    .find("console.log(requiredValue)")
                    .unwrap()
        );
        store
            .edit(
                root,
                Some(&key),
                source.replace("api.example", "other.example"),
            )
            .unwrap();
        assert!(store.sources().is_empty());
        store
            .edit(
                root,
                Some(&key),
                source.replace(url, "https://library.example/changed.js"),
            )
            .unwrap();
        assert_eq!(
            store.activation(&key).unwrap().1,
            ["https://library.example/changed.js"]
        );
    }
}
