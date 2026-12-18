#![forbid(unsafe_code)]
use musicdl_core::error::Result;
use serde::Serialize;
use std::path::PathBuf;
mod common;
mod install;
mod launcher;
pub mod release;
pub mod uninstall;

#[derive(Clone, Debug)]
pub struct Options {
    pub root: PathBuf,
    pub check: bool,
    pub dry_run: bool,
    pub no_system: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub checked: bool,
    pub installed: bool,
    pub command: Option<PathBuf>,
    pub bin_dir: PathBuf,
}

pub async fn run(options: Options) -> Result<Summary> {
    tokio::task::spawn_blocking(move || install::run(options, None))
        .await
        .map_err(|error| common::fail(error.to_string()))?
}
