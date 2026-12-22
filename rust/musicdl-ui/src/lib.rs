#![forbid(unsafe_code)]

mod artwork;
pub mod broker;
pub mod cli;
pub mod dashboard;
mod discord;
mod downloads;
pub mod modal;
mod player;
mod render;
mod settings;
mod terminal;
mod tune;

pub use cli::CliPrompts;
pub use dashboard::{Dashboard, Tab, launch_dashboard};
