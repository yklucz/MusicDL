use crossterm::style::Colored;
use image::{DynamicImage, ImageFormat};
use musicdl_core::types::LibraryTrack;
use musicdl_media::process::{RunOptions, Runner};
use ratatui::{Frame, layout::Rect};
use ratatui_image::{
    StatefulImage,
    picker::{Picker, ProtocolType},
    protocol::StatefulProtocol,
};
use std::{cell::RefCell, path::Path, time::Duration};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CoverKey {
    id: String,
    mtime: u64,
}

pub(crate) struct Artwork {
    picker: Picker,
    key: Option<CoverKey>,
    cancel: Option<CancellationToken>,
    picture: RefCell<Option<StatefulProtocol>>,
}

impl Default for Artwork {
    fn default() -> Self {
        Self {
            picker: Picker::halfblocks(),
            key: None,
            cancel: None,
            picture: RefCell::new(None),
        }
    }
}

impl Artwork {
    pub fn detect_ghostty(&mut self) {
        let ghostty = std::env::var("TERM_PROGRAM").as_deref() == Ok("ghostty")
            || std::env::var("TERM").as_deref() == Ok("xterm-ghostty");
        if ghostty && let Ok(picker) = Picker::from_query_stdio() {
            self.picker = picker;
        }
    }

    pub fn request(
        &mut self,
        track: Option<&LibraryTrack>,
        application: &CancellationToken,
    ) -> Option<(CoverKey, CancellationToken)> {
        let key = track.map(|track| CoverKey {
            id: track.id.clone(),
            mtime: track.mtime.to_bits(),
        });
        if self.key == key {
            return None;
        }
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.picture.get_mut().take();
        self.key = key.clone();
        let key = key?;
        let cancel = application.child_token();
        self.cancel = Some(cancel.clone());
        Some((key, cancel))
    }

    pub fn set(&mut self, key: CoverKey, image: Option<DynamicImage>) {
        if self.key.as_ref() == Some(&key) {
            self.cancel.take();
            *self.picture.get_mut() = image.map(|image| self.picker.new_resize_protocol(image));
        }
    }

    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, track: &LibraryTrack) -> bool {
        if !self
            .key
            .as_ref()
            .is_some_and(|key| key.id == track.id && key.mtime == track.mtime.to_bits())
        {
            return false;
        }
        if self.picker.protocol_type() == ProtocolType::Halfblocks
            && Colored::ansi_color_disabled_memoized()
        {
            return false;
        }
        let mut picture = self.picture.borrow_mut();
        let Some(picture) = picture.as_mut() else {
            return false;
        };
        frame.render_stateful_widget(StatefulImage::default(), area, picture);
        true
    }
}

pub(crate) async fn embedded_cover(
    runner: &dyn Runner,
    ffmpeg: &str,
    track: &Path,
    cancel: CancellationToken,
) -> Option<DynamicImage> {
    let directory = tempfile::tempdir().ok()?;
    let output = directory.path().join("cover.png");
    let args = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-n",
        "-protocol_whitelist",
        "file,pipe",
        "-i",
        track.to_str()?,
        "-map",
        "0:v:disp:attached_pic",
        "-an",
        "-frames:v",
        "1",
        "-vf",
        "scale=320:320:force_original_aspect_ratio=decrease,setsar=1",
        "-update",
        "1",
        output.to_str()?,
    ]
    .map(String::from);
    runner
        .run(
            ffmpeg,
            &args,
            RunOptions {
                cancel,
                timeout: Duration::from_secs(10),
                max_output: 128 * 1024,
                ..RunOptions::default()
            },
        )
        .await
        .ok()?;
    if tokio::fs::metadata(&output).await.ok()?.len() > 512 * 1024 {
        return None;
    }
    let bytes = tokio::fs::read(&output).await.ok()?;
    tokio::task::spawn_blocking(move || {
        image::load_from_memory_with_format(&bytes, ImageFormat::Png)
    })
    .await
    .ok()?
    .ok()
}
