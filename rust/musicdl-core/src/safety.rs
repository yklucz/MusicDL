use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::IpAddr,
    path::{Component, Path, PathBuf},
    sync::LazyLock,
};

use regex::{Captures, Regex};
use sha2::{Digest, Sha256};
use unicode_normalization::{IsNormalized, UnicodeNormalization, is_nfc_quick};
use url::{Host, Url};

use crate::error::{Error, Result};

fn regex(pattern: &str) -> Regex {
    // INFALLIBLE: every caller supplies a fixed pattern covered by the safety tests.
    Regex::new(pattern).expect("valid built-in safety expression")
}

static CLEAN: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"\x1b\[[0-?]*[ -/]*[@-~]|[\x00-\x1f\x7f-\x9f\u202a-\u202e\u2066-\u2069]")
});
static REPLACE: LazyLock<Regex> = LazyLock::new(|| regex(r#"(?:[<>:"/\\|?*_]|\.{2,})+"#));
static RESERVED: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i-u)^(con|prn|aux|nul|com[1-9]|lpt[1-9])(?:\.|$)"));
static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?-u:\b)((?i-u:authorization|proxy-authorization|cookie|set-cookie))[\x09-\x0d \u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000\ufeff]*:[^\r\n]*",
    )
});
static LOG_URL: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r#"(?i-u:https?)://[^\x09-\x0d \u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000\ufeff<>"']+"#,
    )
});
static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r#"(?-u:\b)((?i-u:authorization|cookie|(?:access[_-]|refresh[_-])?token|password|client[_-]?secret))[\x09-\x0d \u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000\ufeff]*[:=][\x09-\x0d \u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000\ufeff]*(?:"[^"]*"|'[^']*'|[^\x09-\x0d \u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000\ufeff,;]+)"#,
    )
});
static YOUTUBE_HOST: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^(?:(?:www|music|m)\.)?youtube\.com$"));
static VIDEO_ID: LazyLock<Regex> = LazyLock::new(|| regex(r"^[A-Za-z0-9_-]{11}$"));
static PLAYLIST_ID: LazyLock<Regex> = LazyLock::new(|| regex(r"^[A-Za-z0-9_-]{1,200}$"));
static URL_NUMBER: LazyLock<Regex> = LazyLock::new(|| regex(r"^[0-9]{1,8}$"));

/// ECMAScript TrimString/regular-expression whitespace, including FEFF, excluding NEL.
pub fn js_space(ch: char) -> bool {
    matches!(ch, '\u{0009}'..='\u{000d}' | ' ' | '\u{00a0}' | '\u{1680}' |
        '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' |
        '\u{205f}' | '\u{3000}' | '\u{feff}')
}

pub fn clean_text(value: &str) -> String {
    let cleaned = CLEAN.replace_all(value, "");
    if is_nfc_quick(cleaned.chars()) == IsNormalized::Yes {
        cleaned.into_owned()
    } else {
        cleaned.nfc().collect()
    }
}

/// Filename behavior established by the original safeSegment port for valid Unicode text.
pub fn safe_segment(value: &str) -> String {
    let cleaned = clean_text(value);
    let replaced = REPLACE.replace_all(&cleaned, "_");
    let segment = replaced
        .trim_start_matches('.')
        .trim_end_matches(['.', ' '])
        .trim_matches(js_space);
    let segment = if segment.is_empty() {
        "Unknown"
    } else {
        segment
    };
    let mut out = String::with_capacity((segment.len() + 1).min(180));
    if RESERVED.is_match(segment) {
        out.push('_');
    }
    for ch in segment.chars() {
        if out.len() + ch.len_utf8() > 180 {
            break;
        }
        out.push(ch);
    }
    out
}

/// Exact UTF-16 transport for the previously recorded JavaScript edge cases.
/// Ordinary application text uses safe_segment; this preserves unpaired units explicitly.
pub fn safe_segment_utf16(units: &[u16]) -> Vec<u16> {
    let (decoded, origins) = decode_utf16(units.iter().copied());
    let cleaned = CLEAN.replace_all(&decoded, "");
    let units = encode_utf16_origins(&cleaned, origins);
    let (decoded, origins) = decode_utf16(units);
    encode_utf16_origins(&safe_segment(&decoded), origins)
}

pub fn safe_segment_json(value: &serde_json::Value) -> Result<serde_json::Value> {
    if let Some(text) = value.as_str() {
        return Ok(safe_segment(text).into());
    }
    let units: Option<Vec<u16>> = value
        .as_object()
        .filter(|o| o.len() == 1)
        .and_then(|o| o.get("$utf16"))
        .and_then(serde_json::Value::as_array)
        .and_then(|a| {
            a.iter()
                .map(|v| v.as_u64().and_then(|v| u16::try_from(v).ok()))
                .collect()
        });
    if let Some(units) = units {
        let output = safe_segment_utf16(&units);
        return Ok(match String::from_utf16(&output) {
            Ok(text) => text.into(),
            Err(_) => serde_json::json!({"$utf16":output}),
        });
    }
    let message = if value.is_null() {
        "Cannot read properties of null (reading 'replace')"
    } else if value == &serde_json::json!({"$undefined":true}) {
        "Cannot read properties of undefined (reading 'replace')"
    } else {
        "value.replace is not a function"
    };
    Err(Error::new("TypeError", message))
}

fn decode_utf16(units: impl IntoIterator<Item = u16>) -> (String, Vec<u16>) {
    let mut origins = Vec::new();
    let mut decoded = String::new();
    for item in char::decode_utf16(units) {
        let ch = match item {
            Ok('\u{fffd}') => {
                origins.push(0xfffd);
                '\u{fffd}'
            }
            Ok(ch) => ch,
            Err(error) => {
                origins.push(error.unpaired_surrogate());
                '\u{fffd}'
            }
        };
        decoded.push(ch);
    }
    (decoded, origins)
}

fn encode_utf16_origins(text: &str, origins: Vec<u16>) -> Vec<u16> {
    let mut origins = origins.into_iter();
    let mut units = Vec::new();
    for ch in text.chars() {
        if ch == '\u{fffd}' {
            units.push(origins.next().unwrap_or(0xfffd));
        } else {
            units.extend(ch.encode_utf16(&mut [0; 2]).iter().copied());
        }
    }
    units
}

pub fn redact(value: &str) -> String {
    let headers = HEADER.replace_all(value, "$1: [redacted]");
    let cleaned = clean_text(&headers);
    let urls = LOG_URL.replace_all(&cleaned, |captures: &Captures<'_>| {
        let Ok(mut url) = Url::parse(&captures[0]) else {
            return "[URL]".into();
        };
        if url.set_username("").is_err() || url.set_password(None).is_err() {
            return "[URL]".into();
        }
        let identity = if YOUTUBE_HOST.is_match(url.host_str().unwrap_or_default()) {
            url.query_pairs()
                .filter(|(key, value)| match key.as_ref() {
                    "v" => VIDEO_ID.is_match(value),
                    "list" => PLAYLIST_ID.is_match(value),
                    "index" | "start" | "end" => URL_NUMBER.is_match(value),
                    _ => false,
                })
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        url.set_query(None);
        if !identity.is_empty() {
            url.query_pairs_mut().extend_pairs(identity);
        }
        url.set_fragment(None);
        url.to_string()
    });
    SECRET.replace_all(&urls, "$1=[redacted]").into_owned()
}

fn local_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => matches!(
            ip.octets(),
            [0 | 10 | 127, ..] | [169, 254, ..] | [172, 16..=31, ..] | [192, 168, ..]
        ),
        IpAddr::V6(ip) => {
            ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.to_ipv4_mapped().is_some()
        }
    }
}

/// The connection policy also excludes shared-use and reserved address ranges.
pub fn public_ip(address: IpAddr) -> bool {
    !local_ip(address)
        && match address {
            IpAddr::V4(ip) => !matches!(
                ip.octets(),
                [224..=255, ..]
                    | [100, 64..=127, ..]
                    | [192, 0, 0 | 2, _]
                    | [198, 18 | 19, ..]
                    | [198, 51, 100, _]
                    | [203, 0, 113, _]
            ),
            IpAddr::V6(ip) => {
                let [first, second, ..] = ip.segments();
                (0x2000..0x4000).contains(&first)
                    && !matches!(
                        (first, second),
                        (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, 0..=0x0fff)
                    )
            }
        }
}

pub fn validate_url(input: &str, allow_local: bool) -> Result<Url> {
    let invalid = || Error::new("INVALID_URL", "Enter a valid HTTP or HTTPS URL.");
    if input.encode_utf16().count() > 8192
        || input
            .chars()
            .any(|c| js_space(c) || c <= '\u{1f}' || c == '\u{7f}')
    {
        return Err(invalid());
    }
    let mut url = Url::parse(input).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some_and(|p| !p.is_empty())
        || url.host_str().is_none_or(str::is_empty)
    {
        return Err(Error::new(
            "INVALID_URL",
            "Only HTTP(S) URLs without embedded credentials are accepted.",
        ));
    }
    let public_host = match url.host() {
        Some(Host::Ipv4(ip)) => !local_ip(ip.into()),
        Some(Host::Ipv6(ip)) => !local_ip(ip.into()),
        Some(Host::Domain(domain)) => {
            let host = domain.trim_end_matches('.');
            !matches!(host, "localhost" | "local")
                && !host.ends_with(".localhost")
                && !host.ends_with(".local")
        }
        None => false,
    };
    if !allow_local && !public_host {
        return Err(Error::new(
            "INVALID_URL",
            "Local/private URLs are disabled. Enable allowLocalUrls for trusted personal sources.",
        ));
    }
    url.set_fragment(None);
    Ok(url)
}

pub fn home_dir() -> Result<PathBuf> {
    dirs::home_dir().ok_or_else(|| Error::new("HOME", "Cannot determine the home directory."))
}

/// Lexical resolution, deliberately not canonicalization (the target need not exist).
pub fn expand_path(value: impl AsRef<Path>) -> Result<PathBuf> {
    let value = value.as_ref();
    let expanded = match value.to_str() {
        Some("~") => home_dir()?,
        Some(text) if text.starts_with("~/") || text.starts_with("~\\") => {
            home_dir()?.join(&text[2..])
        }
        _ => value.to_path_buf(),
    };
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()?.join(expanded)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

pub fn contained(root: impl AsRef<Path>, destination: impl AsRef<Path>) -> bool {
    let (Ok(root), Ok(destination)) = (expand_path(root), expand_path(destination)) else {
        return false;
    };
    destination.starts_with(root)
}

pub fn ensure_safe_parent(root: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<()> {
    let root = expand_path(root)?;
    let destination = expand_path(destination)?;
    let unsafe_path = || {
        Error::new(
            "UNSAFE_PATH",
            "A destination directory contains an unsafe symlink.",
        )
    };
    if !contained(&root, &destination) {
        return Err(Error::new(
            "UNSAFE_PATH",
            "Destination escapes the configured directory.",
        ));
    }
    fs::create_dir_all(&root)?;
    let base = fs::canonicalize(&root)?;
    let parent = destination.parent().ok_or_else(unsafe_path)?;
    let relative = parent.strip_prefix(&root).map_err(|_| unsafe_path())?;
    let mut current = root;
    for part in relative.components() {
        current.push(part.as_os_str());
        match fs::create_dir(&current) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let metadata = fs::symlink_metadata(&current)?;
        if metadata.file_type().is_symlink()
            || !metadata.is_dir()
            || !contained(&base, fs::canonicalize(&current)?)
        {
            return Err(unsafe_path());
        }
    }
    Ok(())
}

pub fn exists(file: impl AsRef<Path>) -> Result<bool> {
    match fs::symlink_metadata(file) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub fn copy_exclusive(source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<()> {
    let mut source = File::open(source)?;
    let mut target = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination.as_ref())?;
    let copied = io::copy(&mut source, &mut target).and_then(|_| {
        target.flush()?;
        target.set_permissions(source.metadata()?.permissions())
    });
    if let Err(error) = copied {
        drop(target);
        let _ = fs::remove_file(destination);
        return Err(error.into());
    }
    Ok(())
}

pub fn publish_exclusive(source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<()> {
    place_exclusive(source.as_ref(), destination)?;
    fs::remove_file(source)?;
    Ok(())
}

/// Publish staged bytes without removing the source. The caller owns staging cleanup.
pub fn place_exclusive(source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<()> {
    let source = source.as_ref();
    let destination = destination.as_ref();
    match fs::hard_link(source, destination) {
        Ok(()) => {}
        Err(error) if copy_link_fallback(&error) => copy_exclusive(source, destination)?,
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn copy_link_fallback(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::CrossesDevices | io::ErrorKind::Unsupported
    ) {
        return true;
    }
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        error.raw_os_error() == Some(5) || error.raw_os_error() == Some(50)
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

pub fn hash_file(file: impl AsRef<Path>) -> Result<String> {
    let mut file = File::open(file)?;
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(hex_digest(&hash.finalize()))
}

pub fn hash_bytes(bytes: &[u8]) -> String {
    hex_digest(&Sha256::digest(bytes))
}

fn hex_digest(digest: &[u8]) -> String {
    let mut out = String::with_capacity(digest.len() * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &byte in digest {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 15)] as char);
    }
    out
}
