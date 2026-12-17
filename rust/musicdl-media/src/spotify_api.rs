//! Credential-free playlist metadata from Spotify's public pages.
use crate::{spotify::PlaylistPager, spotify_page};
use async_trait::async_trait;
use futures_util::{StreamExt, TryStreamExt, stream};
use musicdl_core::error::{Error, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use std::future::Future;

const PAGE_SIZE: usize = 30;

pub(crate) struct PublicPlaylist {
    id: String,
    snapshot: Option<Snapshot>,
}

impl PublicPlaylist {
    pub(crate) fn new(id: &str) -> Self {
        Self {
            id: id.into(),
            snapshot: None,
        }
    }
}

#[async_trait]
impl PlaylistPager for PublicPlaylist {
    async fn page(&mut self, limit: u32, offset: u32) -> Result<Value> {
        if self.snapshot.is_none() {
            let preview = spotify_page::read("playlist", &self.id).await?;
            let (received, total) = preview_counts(&preview)?;
            let embed = if received < total {
                Some(
                    spotify_page::read_playlist_embed(&self.id)
                        .await
                        .map_err(|error| count_error(received, total, &error.message))?,
                )
            } else {
                None
            };
            self.snapshot = Some(Snapshot::new(preview, embed)?);
        }
        self.snapshot
            .as_ref()
            .expect("playlist snapshot initialized")
            .page(limit as usize, offset as usize, |id| async move {
                spotify_page::read("track", &id).await
            })
            .await
    }
}

fn count_error(received: usize, total: usize, detail: &str) -> Error {
    Error::new(
        "INCOMPLETE_METADATA",
        format!(
            "Spotify exposed {received} of {total} playlist entries. {detail} No tracks were queued."
        ),
    )
}

fn preview_counts(preview: &Value) -> Result<(usize, usize)> {
    let content = &preview["content"];
    let bad = || {
        Error::new(
            "INCOMPLETE_METADATA",
            "Spotify's public playlist has no verifiable count. No tracks were queued.",
        )
    };
    let total = content["totalCount"]
        .as_u64()
        .filter(|total| *total <= 10_000)
        .ok_or_else(bad)? as usize;
    let received = content["items"].as_array().ok_or_else(bad)?.len();
    let paging = &content["pagingInfo"];
    if total == 0
        || received > total
        || (!paging["offset"].is_null() && paging["offset"].as_u64() != Some(0))
        || (!paging["nextOffset"].is_null()
            && (received == total || paging["nextOffset"].as_u64() != Some(received as u64)))
    {
        return Err(count_error(
            received,
            total,
            "The public preview is empty or inconsistent.",
        ));
    }
    Ok((received, total))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EmbedTrack {
    uri: String,
    uid: Option<String>,
    is_playable: bool,
}

impl EmbedTrack {
    fn track_id(&self) -> Option<&str> {
        self.uri
            .strip_prefix("spotify:track:")
            .filter(|id| id.len() == 22 && id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
    }
    fn is_non_music(&self) -> bool {
        self.uri.starts_with("spotify:local:") || self.uri.starts_with("spotify:episode:")
    }
}

struct Snapshot {
    header: Value,
    preview: Vec<Value>,
    tail: Vec<EmbedTrack>,
    total: usize,
}

impl Snapshot {
    fn new(mut preview: Value, embed: Option<Value>) -> Result<Self> {
        let (received, total) = preview_counts(&preview)?;
        let items = preview["content"]["items"]
            .take()
            .as_array_mut()
            .map(std::mem::take)
            .unwrap_or_default();
        let mut tail = Vec::new();
        if received < total {
            let embed = embed
                .ok_or_else(|| count_error(received, total, "The public embed is unavailable."))?;
            if embed["uri"] != preview["uri"] {
                return Err(count_error(
                    received,
                    total,
                    "The embed identifies a different playlist.",
                ));
            }
            let rows: Vec<EmbedTrack> = serde_json::from_value(embed["trackList"].clone())
                .map_err(|_| {
                    count_error(
                        received,
                        total,
                        "The embed's ordered track list could not be read.",
                    )
                })?;
            if rows.len() != total {
                return Err(count_error(
                    received.max(rows.len()),
                    total,
                    "The public embed did not expose the complete playlist.",
                ));
            }
            for (index, (item, row)) in items.iter().zip(&rows).enumerate() {
                let uri = item["itemV3"]["data"]["uri"]
                    .as_str()
                    .or_else(|| item["itemV2"]["data"]["uri"].as_str());
                if uri != Some(row.uri.as_str()) {
                    return Err(count_error(
                        index,
                        total,
                        "The public playlist and embed disagree on track order.",
                    ));
                }
            }
            tail = rows.into_iter().skip(received).collect();
        }
        // Every page below is a slice of the same public response and embed snapshot.
        let header = json!({
            "uri": preview["uri"],
            "name": preview["name"],
            "ownerV2": preview["ownerV2"],
            "revisionId": preview["revisionId"].as_str().unwrap_or("public-page-snapshot"),
        });
        Ok(Self {
            header,
            preview: items,
            tail,
            total,
        })
    }

    async fn page<F: Future<Output = Result<Value>>>(
        &self,
        limit: usize,
        offset: usize,
        read: impl Fn(String) -> F,
    ) -> Result<Value> {
        if limit == 0 || offset >= self.total {
            return Err(count_error(
                offset,
                self.total,
                "The requested page is outside the playlist.",
            ));
        }
        let end = self.total.min(offset + limit.min(PAGE_SIZE));
        let entries: Vec<Value> = stream::iter(offset..end)
            .map(|index| {
                let read = &read;
                async move {
                    if let Some(item) = self.preview.get(index) {
                        return Ok(item.clone());
                    }
                    let row = &self.tail[index - self.preview.len()];
                    let invalid =
                        || count_error(index, self.total, "Track details could not be verified.");
                    let item =
                        if row.is_non_music() || (!row.is_playable && row.track_id().is_some()) {
                            json!({"__typename":"RestrictedContent"})
                        } else {
                            let id = row.track_id().ok_or_else(invalid)?;
                            let item = read(id.into()).await.map_err(|_| invalid())?;
                            if item["uri"] != row.uri {
                                return Err(invalid());
                            }
                            item
                        };
                    Ok(json!({"uid":row.uid,"itemV2":{"data":item}}))
                }
            })
            .buffered(4)
            .try_collect()
            .await?;
        let mut playlist = self.header.clone();
        playlist["content"] = json!({
            "totalCount":self.total, "items":entries,
            "pagingInfo":{"offset":offset,"nextOffset":(end < self.total).then_some(end)},
        });
        Ok(json!({"data":{"playlistV2":playlist}}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::PlaylistPages;

    const URI: &str = "spotify:playlist:abcdefghijklmnopqrstuv";
    const URL: &str = "https://open.spotify.com/playlist/abcdefghijklmnopqrstuv";

    fn track_uri(position: usize) -> String {
        format!("spotify:track:{position:022}")
    }

    fn detail(uri: &str) -> Value {
        json!({"uri":uri,"name":"Song","artists":{"items":[{"name":"Artist"}]},
            "trackDuration":{"totalMilliseconds":180_000},
            "albumOfTrack":{"name":"Album","coverArt":{"sources":[{"url":"https://i.scdn.co/image/fixture"}]}}})
    }

    async fn read_track(id: String) -> Result<Value> {
        Ok(detail(&format!("spotify:track:{id}")))
    }

    fn preview(total: usize) -> Value {
        json!({"uri":URI,"name":"Fixture playlist","content":{"totalCount":total,
            "items": (1..=PAGE_SIZE).map(|n| json!({"itemV2":{"data":detail(&track_uri(n))}})).collect::<Vec<_>>(),
            "pagingInfo":{"nextOffset":PAGE_SIZE}}})
    }

    fn embed(count: usize) -> Value {
        json!({"uri":URI,"trackList":(1..=count)
            .map(|n| json!({"uri":track_uri(n),"uid":n.to_string(),"isPlayable":true}))
            .collect::<Vec<_>>()})
    }

    #[tokio::test]
    async fn public_snapshot_accounts_for_all_66_tracks_in_order_across_pages() -> Result<()> {
        let snapshot = Snapshot::new(preview(66), Some(embed(66)))?;
        let mut pages = PlaylistPages::default();
        for end in [30, 60, 66] {
            let page = snapshot.page(100, pages.offset(), read_track).await?;
            assert_eq!(pages.accept(&page)?, (end, 66));
        }
        let tracks = pages.finish(URL)?.tracks;
        assert_eq!(tracks.len(), 66);
        for (index, track) in tracks.iter().enumerate() {
            assert_eq!(format!("spotify:track:{}", track.id), track_uri(index + 1));
            assert_eq!(track.collection_position, Some((index + 1) as f64));
            assert!(track.artwork_url.is_some());
        }
        Ok(())
    }

    #[tokio::test]
    async fn complete_snapshot_preserves_order_across_30_100_and_156() -> Result<()> {
        let snapshot = Snapshot::new(preview(156), Some(embed(156)))?;
        let mut pages = PlaylistPages::default();
        for end in [30, 60, 90, 100, 130, 156] {
            let offset = pages.offset();
            let page = snapshot.page(end - offset, offset, read_track).await?;
            assert_eq!(pages.accept(&page)?, (end, 156));
            assert_eq!(pages.complete(), end == 156);
        }
        let collection = pages.finish(URL)?;
        assert_eq!(collection.total_count, 156);
        assert_eq!(collection.tracks.len(), 156);
        for (index, track) in collection.tracks.iter().enumerate() {
            assert_eq!(format!("spotify:track:{}", track.id), track_uri(index + 1));
            assert_eq!(track.collection_position, Some((index + 1) as f64));
            assert_eq!(
                track.artwork_url.as_deref(),
                Some("https://i.scdn.co/image/fixture")
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_embed_truncated_to_100_of_156_positions() {
        let error = Snapshot::new(preview(156), Some(embed(100)))
            .err()
            .expect("incomplete embed");
        assert_eq!(error.code, "INCOMPLETE_METADATA");
        assert!(error.message.contains("100 of 156 playlist entries"));
    }

    #[tokio::test]
    async fn rejects_changed_total_before_finishing_playlist() -> Result<()> {
        let snapshot = Snapshot::new(preview(156), Some(embed(156)))?;
        let mut pages = PlaylistPages::default();
        let first = snapshot.page(PAGE_SIZE, 0, read_track).await?;
        assert_eq!(pages.accept(&first)?, (30, 156));

        let mut next = snapshot.page(PAGE_SIZE, pages.offset(), read_track).await?;
        next["data"]["playlistV2"]["content"]["totalCount"] = json!(157);
        let error = pages.accept(&next).expect_err("changed total");
        assert_eq!(error.code, "INCOMPLETE_METADATA");
        assert!(error.message.contains("playlist changed during pagination"));
        assert_eq!(pages.offset(), 30);
        assert_eq!(
            pages.finish(URL).expect_err("partial playlist").code,
            "INCOMPLETE_METADATA"
        );
        Ok(())
    }

    #[test]
    fn rejects_preview_embed_disagreement_and_incomplete_counts() {
        let err = Snapshot::new(preview(66), Some(embed(65))).err().unwrap();
        assert!(err.message.contains("65 of 66"));
        let mut changed = embed(66);
        changed["trackList"].as_array_mut().unwrap().swap(0, 1);
        assert!(
            Snapshot::new(preview(66), Some(changed))
                .err()
                .unwrap()
                .message
                .contains("disagree")
        );
        assert!(
            preview_counts(&json!({"content":{"totalCount":0,"items":[]}}))
                .unwrap_err()
                .message
                .contains("0 of 0")
        );
    }
}
