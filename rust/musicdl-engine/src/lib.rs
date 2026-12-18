#![forbid(unsafe_code)]

pub mod app;
pub mod collections;
pub mod doctor;
mod enrollment;
pub mod manager;
mod manifest;
mod playlist_publication;
pub mod source;

pub use app::{DownloadFlags, DownloadSummary, LocalPlaylistRequest, MusicDL};
pub use manager::{DownloadManager, EnqueueResult};
