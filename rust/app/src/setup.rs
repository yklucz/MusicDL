use clap::ArgMatches;
use musicdl_core::error::{Error, Result};
use musicdl_setup::Options;
use std::path::PathBuf;

pub async fn run(matches: &ArgMatches) -> Result<()> {
    if matches.get_flag("bundled") {
        musicdl_setup::release::setup_bundle(env!("CARGO_PKG_VERSION")).await?;
        return Ok(());
    }
    let check = matches.get_flag("check");
    let dry_run = matches.get_flag("dry-run");
    let no_system = matches.get_flag("no-system");
    if matches.get_flag("release") {
        musicdl_setup::release::setup(env!("CARGO_PKG_VERSION"), check, dry_run, no_system).await?;
        return Ok(());
    }
    let root = if let Some(root) = matches.get_one::<String>("root") {
        PathBuf::from(root)
    } else {
        let executable = std::env::current_exe()?;
        executable
            .ancestors()
            .skip(1)
            .find(|directory| directory.join("rust/app/Cargo.toml").is_file())
            .map(PathBuf::from)
            .ok_or_else(|| {
                Error::new(
                    "SETUP",
                    "Run the installer from a MusicDL checkout or supply --root.",
                )
            })?
    };
    musicdl_setup::run(Options {
        root,
        check,
        dry_run,
        no_system,
    })
    .await?;
    Ok(())
}
