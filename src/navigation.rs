use url::{Host, Url};

const SEARCH_URL: &str = "https://www.google.com/search";

pub fn destination(input: &str) -> Result<Option<String>, &'static str> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(None);
    }

    if let Some(url) = typed_web_address(input)? {
        return Ok(Some(url.into()));
    }

    Ok(Some(search_address(input)))
}

pub fn search_address(query: &str) -> String {
    let mut search = Url::parse(SEARCH_URL).expect("valid search provider URL");
    search.query_pairs_mut().append_pair("q", query);
    search.into()
}

pub fn google_search_query(address: &str) -> Option<String> {
    let query = address.strip_prefix(SEARCH_URL)?.strip_prefix('?')?;
    let query = query.split('#').next()?;
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(name, _)| name == "q")
        .map(|(_, value)| value.into_owned())
}

pub fn typed_web_address(input: &str) -> Result<Option<Url>, &'static str> {
    let input = input.trim();
    let has_web_scheme = input.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")
    });
    if has_web_scheme {
        return web_url(input)
            .map(Some)
            .ok_or("Enter a valid HTTP or HTTPS address.");
    }
    if input.is_empty() || input.contains(char::is_whitespace) {
        return Ok(None);
    }
    if let Ok(guessed) = Url::parse(&format!("https://{input}"))
        && guessed.username().is_empty()
        && guessed.password().is_none()
    {
        let scheme = match guessed.host() {
            Some(Host::Domain("localhost")) => Some("http"),
            Some(Host::Ipv4(address)) => Some(if address.is_loopback() {
                "http"
            } else {
                "https"
            }),
            Some(Host::Ipv6(address)) => Some(if address.is_loopback() {
                "http"
            } else {
                "https"
            }),
            Some(Host::Domain(domain)) if domain.trim_end_matches('.').contains('.') => {
                Some("https")
            }
            _ => None,
        };
        if let Some(scheme) = scheme {
            return Ok(web_url(&format!("{scheme}://{input}")));
        }
    }
    if input.contains("://") || Url::parse(input).is_ok() {
        return Err("The address bar supports HTTP and HTTPS addresses.");
    }
    Ok(None)
}

pub fn web_url(address: &str) -> Option<Url> {
    let url = Url::parse(address).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.host().is_some()).then_some(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enters_web_addresses_and_local_development_urls() {
        for (input, expected) in [
            (" example.com ", "https://example.com/"),
            (
                "https://münich.example/a",
                "https://xn--mnich-kva.example/a",
            ),
            ("example.com:8080/a", "https://example.com:8080/a"),
            ("localhost:3000", "http://localhost:3000/"),
            ("127.0.0.1:443", "http://127.0.0.1:443/"),
            ("[::1]:4000/path", "http://[::1]:4000/path"),
        ] {
            assert_eq!(destination(input).unwrap().as_deref(), Some(expected));
        }
    }

    #[test]
    fn searches_google_and_encodes_text() {
        assert_eq!(
            destination("rust").unwrap().as_deref(),
            Some("https://www.google.com/search?q=rust")
        );
        assert_eq!(
            destination("rust & 東京").unwrap().as_deref(),
            Some("https://www.google.com/search?q=rust+%26+%E6%9D%B1%E4%BA%AC")
        );
        assert_eq!(destination("   "), Ok(None));
    }

    #[test]
    fn rejects_explicit_unsupported_schemes() {
        for input in [
            "javascript:alert(1)",
            "data:text/html,hi",
            "file:///C:/",
            "ftp://example.com",
        ] {
            assert!(destination(input).is_err());
        }
    }
}
