//! Browser chrome evidence and bounded website matching; never log full URLs.
use crate::runner::ElementRow;
use reqwest::Url;
use serde_json::Value;
#[derive(Clone, Debug)]
pub(crate) struct Location {
    pub url: Url,
    pub full: bool,
}
impl Location {
    pub fn host(&self) -> &str {
        self.url.host_str().unwrap_or("")
    }
}
fn parse(raw: &str) -> Option<Location> {
    let value:String=raw.chars().filter(|c|!matches!(c,'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'|'\u{feff}')).collect();
    let value = value.trim();
    if value.is_empty()
        || value.len() > 8192
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let full = value.starts_with("https://") || value.starts_with("http://");
    let url_text = if full {
        value.to_string()
    } else {
        format!("https://{value}")
    };
    let url = Url::parse(&url_text).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    if host.parse::<std::net::IpAddr>().is_err()
        && host != "localhost"
        && (!host.contains('.') || host.starts_with('.') || host.ends_with('.'))
    {
        return None;
    }
    Some(Location { url, full })
}
fn address(row: &ElementRow) -> bool {
    let recognized = |text: &str| {
        matches!(
            text.trim().to_lowercase().as_str(),
            "url"
                | "address"
                | "address and search"
                | "address and search bar"
                | "地址"
                | "地址和搜索"
                | "网址"
                | "網址"
                | "アドレス"
                | "検索またはurlを入力"
                | "urlを入力"
        )
    };
    recognized(&row.label) || row.identifier.as_deref().is_some_and(recognized)
}
/// Only identified native address controls, never webpage content or titles.
/// A focused/editing address field may contain an uncommitted navigation draft.
pub(crate) fn location(rows: &[ElementRow]) -> Option<Location> {
    let height = rows
        .iter()
        .find(|row| row.kind == "Application")
        .map(|row| row.rect[3])
        .filter(|height| height.is_finite() && *height > 0.0)?;
    // Do not fall through to a second collapsed label while the omnibox is
    // editing an uncommitted destination.
    if rows.iter().any(|row| {
        !row.web_content
            && row.visible != Some(false)
            && row.focused == Some(true)
            && address(row)
            && matches!(row.kind.as_str(), "TextField" | "SearchField")
    }) {
        return None;
    }
    let mut candidates = Vec::new();
    for row in rows {
        if row.web_content
            || row.visible == Some(false)
            || row.value_unavailable
            || row.value_truncated == Some(true)
            || row.focused == Some(true)
            || !row.rect.iter().all(|n| n.is_finite())
            || row.rect[2] <= 0.0
            || row.rect[3] <= 0.0
        {
            continue;
        }
        if !matches!(
            row.kind.as_str(),
            "Button" | "TextField" | "SearchField" | "StaticText"
        ) {
            continue;
        }
        // A native toolbar may also contain a page-controlled tab/title.
        // An address role is required even when native bar ancestry is known.
        if !address(row)
            || !(row.browser_chrome || row.rect[1] < height * 0.3 || row.rect[1] > height * 0.7)
        {
            continue;
        }
        let candidate = row
            .value
            .as_deref()
            .and_then(parse)
            .or_else(|| parse(&row.label));
        if let Some(candidate) = candidate {
            candidates.push(candidate);
        }
    }
    let mut candidates = candidates.into_iter();
    let mut first = candidates.next()?;
    for candidate in candidates {
        if first.url.origin() != candidate.url.origin() {
            return None;
        }
        if first.full && candidate.full && first.url != candidate.url {
            return None;
        }
        if candidate.full {
            first = candidate;
        }
    }
    Some(first)
}
fn same_host(a: &Url, b: &Url) -> bool {
    a.host_str() == b.host_str() && a.port_or_known_default() == b.port_or_known_default()
}
fn same_base(a: &Url, b: &Url) -> bool {
    let (Some(ah), Some(bh)) = (a.host_str(), b.host_str()) else {
        return false;
    };
    if ah
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .is_ok()
        || bh
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok()
    {
        return same_host(a, b);
    }
    match (psl::domain_str(ah), psl::domain_str(bh)) {
        (Some(a), Some(b)) => a == b,
        _ => !ah.contains('.') && same_host(a, b),
    }
}
/// Default/base-domain, host and exact policies are supported. Restrictive,
/// unknown, regex and prefix policies are never widened to a domain match.
pub(crate) fn uri_matches(uri: &Value, page: &Location) -> bool {
    let (raw, policy) = match uri {
        Value::String(raw) => (raw.as_str(), 0),
        Value::Object(object) => {
            let Some(raw) = object.get("uri").and_then(Value::as_str) else {
                return false;
            };
            let policy = match object.get("match") {
                None | Some(Value::Null) => 0,
                Some(value) => match value.as_u64() {
                    Some(policy) => policy,
                    _ => return false,
                },
            };
            (raw, policy)
        }
        _ => return false,
    };
    let Some(saved) = parse(raw) else {
        return false;
    };
    if page.url.scheme() == "http" && saved.url.scheme() == "https" {
        return false;
    }
    match policy {
        0 => same_base(&saved.url, &page.url),
        1 => same_host(&saved.url, &page.url),
        3 => page.full && saved.full && saved.url == page.url,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(kind: &str, label: &str, value: Option<&str>, y: f64) -> ElementRow {
        ElementRow {
            kind: kind.into(),
            label: label.into(),
            value: value.map(str::to_string),
            rect: [20.0, y, 350.0, 44.0],
            ..Default::default()
        }
    }
    fn root() -> ElementRow {
        ElementRow {
            kind: "Application".into(),
            rect: [0.0, 0.0, 390.0, 844.0],
            ..Default::default()
        }
    }
    #[test]
    fn native_bottom_chrome_is_origin_evidence_but_page_text_email_and_editing_drafts_are_not() {
        let mut title = row("StaticText", "google.com", None, 20.0);
        title.browser_chrome = true;
        assert!(
            location(&[root(), title]).is_none(),
            "a native tab title is not an address"
        );
        let mut rows = vec![
            root(),
            row("StaticText", "google.com", None, 20.0),
            row("TextField", "Email", Some("me@google.com"), 80.0),
            row("Button", "URL", Some("\u{200e}accounts.google.com"), 760.0),
        ];
        assert_eq!(location(&rows).unwrap().host(), "accounts.google.com");
        rows[3].focused = Some(true);
        assert!(location(&rows).is_none());
        rows[3].focused = None;
        rows[3].web_content = true;
        assert!(
            location(&rows).is_none(),
            "a webpage cannot mint address evidence"
        );
        rows[3].web_content = false;
        rows.push(row("Button", "Address", Some("evil.example.org"), 60.0));
        assert!(
            location(&rows).is_none(),
            "conflicting native addresses refuse"
        );
    }
    #[test]
    fn domain_matching_uses_private_suffix_boundaries_and_keeps_restrictive_uri_modes() {
        let page = parse("https://accounts.google.com/login").unwrap();
        assert!(uri_matches(&serde_json::json!("https://google.com"), &page));
        assert!(!uri_matches(
            &serde_json::json!("https://google.com.evil.org"),
            &page
        ));
        let tenant = parse("https://alice.github.io/login").unwrap();
        assert!(!uri_matches(
            &serde_json::json!("https://bob.github.io"),
            &tenant
        ));
        assert!(!uri_matches(
            &serde_json::json!("https://github.io"),
            &tenant
        ));
        assert!(!uri_matches(
            &serde_json::json!({"uri":"https://google.com","match":1}),
            &page
        ));
        assert!(!uri_matches(
            &serde_json::json!({"uri":"https://accounts.google.com/login","match":5}),
            &page
        ));
        assert!(uri_matches(
            &serde_json::json!({"uri":"https://accounts.google.com/login","match":3}),
            &page
        ));
        assert!(!uri_matches(
            &serde_json::json!({"uri":"https://accounts.google.com/login","match":3}),
            &parse("accounts.google.com").unwrap()
        ));
        assert!(!uri_matches(
            &serde_json::json!("https://google.com"),
            &parse("http://accounts.google.com").unwrap()
        ));
        assert!(!uri_matches(
            &serde_json::json!("http://127.0.0.1"),
            &parse("http://128.0.0.1").unwrap()
        ));
    }
}
