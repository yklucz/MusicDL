use clap::ArgMatches;
use musicdl_core::error::{Error, Result};
use musicdl_setup::Options;
use std::path::PathBuf;

pub async fn run(matches: &ArgMatches) -> Result<()> {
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
        check: matches.get_flag("check"),
        dry_run: matches.get_flag("dry-run"),
        no_system: matches.get_flag("no-system"),
    })
    .await?;
    Ok(())
}
