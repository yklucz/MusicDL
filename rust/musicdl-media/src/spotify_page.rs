//! Read catalog metadata already delivered by Spotify's public web page.
use base64::{Engine, engine::general_purpose::STANDARD};
use musicdl_core::{
    error::{Error, Result},
    http::client_builder,
};
use serde_json::Value;
use std::{sync::LazyLock, time::Duration};

static STATE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"(?s)<script\b[^>]*\bid="initialState"[^>]*>([^<]+)</script>"#)
        .expect("public state script pattern")
});
static EMBED_STATE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"(?s)<script\b[^>]*\bid="__NEXT_DATA__"[^>]*>([^<]+)</script>"#)
        .expect("public embed state script pattern")
});
static CLIENT: LazyLock<std::result::Result<reqwest::Client, reqwest::Error>> =
    LazyLock::new(|| {
        client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
    });
const LIMIT: usize = 8 * 1024 * 1024;

fn page_format() -> Error {
    Error::new(
        "PUBLIC_PAGE_FORMAT",
        "Spotify's public page did not include the requested catalog metadata.",
    )
}

fn entity(html: &str, uri: &str) -> Result<Value> {
    let encoded = STATE
        .captures(html)
        .and_then(|part| part.get(1))
        .ok_or_else(page_format)?;
    let bytes = STANDARD
        .decode(encoded.as_str().trim())
        .map_err(|_| page_format())?;
    let mut state: Value = serde_json::from_slice(&bytes).map_err(|_| page_format())?;
    let record = state["entities"]["items"]
        .get_mut(uri)
        .map(Value::take)
        .filter(Value::is_object)
        .ok_or_else(page_format)?;
    if record["uri"].as_str() != Some(uri) {
        return Err(page_format());
    }
    Ok(record)
}

pub(crate) async fn read(kind: &str, id: &str) -> Result<Value> {
    if !matches!(kind, "track" | "album" | "playlist")
        || id.len() != 22
        || !id.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return Err(Error::new("UNSUPPORTED", "Invalid Spotify URL."));
    }
    let html = read_html(&format!("{kind}/{id}")).await?;
    entity(&html, &format!("spotify:{kind}:{id}"))
}

pub(crate) async fn read_playlist_embed(id: &str) -> Result<Value> {
    if id.len() != 22 || !id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err(Error::new("UNSUPPORTED", "Invalid Spotify URL."));
    }
    let html = read_html(&format!("embed/playlist/{id}")).await?;
    let state = EMBED_STATE
        .captures(&html)
        .and_then(|parts| parts.get(1))
        .ok_or_else(page_format)?;
    let mut value: Value = serde_json::from_str(state.as_str()).map_err(|_| page_format())?;
    let entity = value["props"]["pageProps"]["state"]["data"]["entity"].take();
    if entity["type"] != "playlist" || entity["uri"] != format!("spotify:playlist:{id}") {
        return Err(page_format());
    }
    Ok(entity)
}

async fn read_html(path: &str) -> Result<String> {
    let network = || Error::retryable("METADATA", "Could not load Spotify's public page.");
    let mut response = CLIENT
        .as_ref()
        .map_err(|_| network())?
        .get(format!("https://open.spotify.com/{path}"))
        .send()
        .await
        .map_err(|_| network())?;
    match response.status().as_u16() {
        200 => (),
        401 | 403 | 404 | 410 => {
            return Err(Error::new(
                "UNAVAILABLE",
                "Spotify's public page is unavailable or access was denied.",
            ));
        }
        _ => {
            return Err(Error::retryable(
                "METADATA",
                "Spotify's public page returned an unexpected response.",
            ));
        }
    }
    let mut html = Vec::new();
    while let Some(bytes) = response.chunk().await.map_err(|_| network())? {
        if html.len().saturating_add(bytes.len()) > LIMIT {
            return Err(Error::new(
                "OUTPUT_LIMIT",
                "Spotify's public metadata page exceeds 8 MB.",
            ));
        }
        html.extend_from_slice(&bytes);
    }
    String::from_utf8(html).map_err(|_| page_format())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selects_only_the_requested_public_record() {
        let uri = "spotify:track:1234567890123456789012";
        let data = serde_json::json!({"entities":{"items":{(uri):{"uri":uri,"name":"Test"}}}});
        let html = format!(
            r#"<script id="initialState" type="text/plain">{}</script>"#,
            STANDARD.encode(data.to_string())
        );
        assert_eq!(entity(&html, uri).unwrap()["name"], "Test");
        assert!(entity(&html, "spotify:track:other").is_err());
        assert!(entity("invalid", uri).is_err());
    }
}
