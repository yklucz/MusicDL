use futures_util::future::join_all;
use musicdl_core::{safety::redact, settings::Settings};
use musicdl_media::process::{RunOptions, Runner};
use musicdl_media::runtime::ProviderRuntime;
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

pub fn deno_command(config: &Settings) -> String {
    ProviderRuntime::discover(&config.tools).deno
}

pub async fn doctor(
    runner: Arc<dyn Runner>,
    config: &Settings,
    cancel: CancellationToken,
) -> Vec<DoctorCheck> {
    let runtime = ProviderRuntime::discover(&config.tools);
    let tools = vec![
        ("ytdlp", runtime.tools.ytdlp.clone()),
        ("ffmpeg", runtime.tools.ffmpeg.clone()),
        ("ffprobe", runtime.tools.ffprobe.clone()),
        ("deno", runtime.deno.clone()),
    ];
    join_all(tools.into_iter().map(|(name, command)| {
        let runner = runner.clone();
        let cancel = cancel.clone();
        let runtime = runtime.clone();
        async move {
            let options = || RunOptions {
                cancel: cancel.clone(),
                timeout: Duration::from_secs(30),
                max_output: 1024 * 1024,
                path_prepend: runtime.path_prepend.clone(),
                ..RunOptions::default()
            };
            let result = async {
                let version = runner
                    .run(
                        &command,
                        &[if matches!(name, "ffmpeg" | "ffprobe") {
                            "-version".into()
                        } else {
                            "--version".into()
                        }],
                        options(),
                    )
                    .await?;
                if name == "ytdlp" {
                    let help = runner.run(&command, &["--help".into()], options()).await?;
                    let required = [
                        "--no-playlist",
                        "--yes-playlist",
                        "--dump-single-json",
                        "--flat-playlist",
                        "--progress-template",
                        "--no-overwrites",
                        "--ignore-config",
                        "--js-runtimes",
                        "--no-js-runtimes",
                    ];
                    let missing = required
                        .iter()
                        .filter(|flag| !help.stdout.contains(**flag))
                        .copied()
                        .collect::<Vec<_>>();
                    if !missing.is_empty() {
                        return Ok(DoctorCheck {
                            name: name.into(),
                            ok: false,
                            detail: format!("Update required; missing {}", missing.join(", ")),
                        });
                    }
                }
                if name == "ffmpeg" {
                    let encoders = runner
                        .run(
                            &command,
                            &["-hide_banner".into(), "-encoders".into()],
                            options(),
                        )
                        .await?;
                    let missing = ["libmp3lame", "libopus", "aac", "flac"]
                        .into_iter()
                        .filter(|encoder| !encoders.stdout.contains(encoder))
                        .collect::<Vec<_>>();
                    if !missing.is_empty() {
                        return Ok(DoctorCheck {
                            name: name.into(),
                            ok: false,
                            detail: format!("Missing audio encoders: {}", missing.join(", ")),
                        });
                    }
                }
                let text = if version.stdout.is_empty() {
                    version.stderr
                } else {
                    version.stdout
                };
                Ok::<_, musicdl_core::error::Error>(DoctorCheck {
                    name: name.into(),
                    ok: true,
                    detail: redact(text.lines().next().unwrap_or("Available")),
                })
            }
            .await;
            result.unwrap_or_else(|error| DoctorCheck {
                name: name.into(),
                ok: false,
                detail: redact(&error.message),
            })
        }
    }))
    .await
}
