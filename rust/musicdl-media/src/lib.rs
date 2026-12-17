//! Native MusicDL provider adapters. Importing this crate opens no user data or network session.
pub mod audio;
pub mod lyrics;
pub mod metadata;
mod network;
pub mod process;
pub mod resolver;
pub mod runtime;
pub mod spotify;
mod spotify_api;
mod spotify_page;
mod spotify_track_list;
pub mod ytdlp;
