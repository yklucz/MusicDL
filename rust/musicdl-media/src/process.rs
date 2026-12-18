use crate::network::PublicProxy;
use std::{path::PathBuf, process::Stdio, sync::Arc, time::Duration};

use async_trait::async_trait;
use musicdl_core::{
    error::{Error, Result},
    safety::redact,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;

pub type LineReporter = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone)]
pub struct RunOptions {
    pub cancel: CancellationToken,
    pub cwd: Option<PathBuf>,
    pub timeout: Duration,
    pub max_output: usize,
    pub on_line: Option<LineReporter>,
    /// Additional tool directories for this child only; inherited PATH follows.
    pub path_prepend: Vec<PathBuf>,
    /// Route the official yt-dlp process through the per-operation HTTP(S) policy.
    pub public_ytdlp: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            cancel: CancellationToken::new(),
            cwd: None,
            timeout: Duration::from_secs(180),
            max_output: 32 * 1024 * 1024,
            on_line: None,
            path_prepend: Vec::new(),
            public_ytdlp: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunResult {
    pub stdout: String,
    pub stderr: String,
}

#[async_trait]
pub trait Runner: Send + Sync {
    async fn run(&self, command: &str, args: &[String], options: RunOptions) -> Result<RunResult>;
}

#[derive(Clone, Debug, Default)]
pub struct ProcessRunner;

impl ProcessRunner {
    pub fn new() -> Self {
        Self
    }
}

pub(crate) fn tail(value: &str, limit: usize) -> String {
    let chars: Vec<_> = value.chars().rev().take(limit).collect();
    chars.into_iter().rev().collect()
}

fn emit(callback: &Option<LineReporter>, value: &str) -> Result<()> {
    if let Some(callback) = callback {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(value)))
            .map_err(|_| Error::new("CALLBACK", "Provider progress reporting failed."))?;
    }
    Ok(())
}

#[derive(Default)]
struct Output {
    data: Vec<u8>,
    partial: Vec<u8>,
    stderr: bool,
}

impl Output {
    fn receive(&mut self, bytes: &[u8], callback: &Option<LineReporter>) -> Result<()> {
        self.data.extend_from_slice(bytes);
        // Four UTF-8 bytes per character retains at least the original 32k-character tail.
        if self.stderr && self.data.len() > 128_004 {
            self.data.drain(..self.data.len() - 128_004);
        }
        if callback.is_some() {
            self.partial.extend_from_slice(bytes);
            let mut start = 0;
            for index in 0..self.partial.len() {
                if matches!(self.partial[index], b'\r' | b'\n') {
                    if index > start {
                        emit(
                            callback,
                            &String::from_utf8_lossy(&self.partial[start..index]),
                        )?;
                    }
                    start = index + 1;
                }
            }
            self.partial.drain(..start);
        }
        Ok(())
    }

    fn finish(&mut self, callback: &Option<LineReporter>) -> Result<String> {
        if !self.partial.is_empty() {
            emit(callback, &String::from_utf8_lossy(&self.partial))?;
            self.partial.clear();
        }
        let text = String::from_utf8_lossy(&self.data).into_owned();
        Ok(if self.stderr {
            tail(&text, 32_000)
        } else {
            text
        })
    }
}

fn spawn_error(command: &str, error: std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::NotFound {
        let name = command.rsplit(['/', '\\']).next().unwrap_or(command);
        Error::new(
            "TOOL_MISSING",
            format!("Required tool is missing: {name}. Run musicdl doctor."),
        )
    } else {
        Error::new(
            "TOOL_MISSING",
            format!("Could not start tool: {}", redact(&error.to_string())),
        )
    }
}

async fn terminate_tree(child: &mut Child, pid: Option<u32>, force: bool) {
    #[cfg(unix)]
    if let Some(pid) = pid.and_then(|value| i32::try_from(value).ok()) {
        let signal = if force {
            nix::sys::signal::Signal::SIGKILL
        } else {
            nix::sys::signal::Signal::SIGTERM
        };
        let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid), signal);
    }
    #[cfg(windows)]
    if let Some(pid) = pid {
        let mut killer = Command::new("taskkill.exe");
        killer.env_remove("MUSICDL_SPOTIFY_TOKEN");
        killer
            .args(["/pid", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000)
            .kill_on_drop(true);
        if let Ok(mut task) = killer.spawn() {
            let _ = tokio::time::timeout(Duration::from_secs(2), task.wait()).await;
        }
    }
    if force {
        let _ = child.start_kill();
    }
}

async fn read_pipe<T: AsyncRead + Unpin>(
    pipe: &mut Option<T>,
    buffer: &mut [u8],
) -> std::io::Result<usize> {
    match pipe {
        Some(pipe) => pipe.read(buffer).await,
        None => std::future::pending().await,
    }
}

#[async_trait]
impl Runner for ProcessRunner {
    async fn run(&self, command: &str, args: &[String], options: RunOptions) -> Result<RunResult> {
        if options.cancel.is_cancelled() {
            return Err(Error::cancelled());
        }
        if command.is_empty() || command.contains('\0') || args.iter().any(|arg| arg.contains('\0'))
        {
            return Err(Error::new(
                "INVALID_ARGUMENT",
                "Invalid subprocess argument.",
            ));
        }
        let proxy = if options.public_ytdlp {
            Some(PublicProxy::start(&options.cancel).await?)
        } else {
            None
        };
        let mut builder = Command::from(std::process::Command::new(command));
        builder.env_remove("MUSICDL_SPOTIFY_TOKEN");
        if let Some(proxy) = &proxy {
            builder.args([
                "--proxy",
                proxy.url(),
                "--no-plugin-dirs",
                "--downloader",
                "native",
                // Networked FFmpeg fallbacks can open nested protocols which
                // don't use the HTTP proxy. Limit them to local postprocessing.
                "--downloader-args",
                "ffmpeg_i:-protocol_whitelist file,pipe",
            ]);
            for name in [
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
                "http_proxy",
                "https_proxy",
                "all_proxy",
            ] {
                builder.env(name, proxy.url());
            }
            builder.env_remove("no_proxy").env_remove("NO_PROXY");
        }
        builder
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &options.cwd {
            builder.current_dir(cwd);
        }
        if !options.path_prepend.is_empty() {
            let inherited = std::env::var_os("PATH");
            let paths = options.path_prepend.iter().cloned().chain(
                inherited
                    .as_deref()
                    .into_iter()
                    .flat_map(std::env::split_paths),
            );
            let path = std::env::join_paths(paths).map_err(|_| {
                Error::new(
                    "INVALID_ARGUMENT",
                    "Tool search path contains an invalid directory.",
                )
            })?;
            builder.env("PATH", path);
        }
        #[cfg(unix)]
        builder.process_group(0);
        #[cfg(windows)]
        builder.creation_flags(0x0800_0000);
        let mut child = builder
            .spawn()
            .map_err(|error| spawn_error(command, error))?;
        let pid = child.id();
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let mut out = Output::default();
        let mut err = Output {
            stderr: true,
            ..Output::default()
        };
        let mut out_bytes = [0_u8; 8192];
        let mut err_bytes = [0_u8; 8192];
        let deadline = Instant::now() + options.timeout;
        let mut force_at = deadline;
        let mut count = 0usize;
        let mut status = None;
        let mut reason: Option<Error> = None;
        loop {
            if status.is_some() && stdout.is_none() && stderr.is_none() {
                break;
            }
            enum Event {
                Out(std::io::Result<usize>),
                Err(std::io::Result<usize>),
                Exit(std::io::Result<std::process::ExitStatus>),
                Cancel,
                Deadline,
                Force,
            }
            let event = tokio::select! {
                bytes = read_pipe(&mut stdout, &mut out_bytes), if stdout.is_some() => Event::Out(bytes),
                bytes = read_pipe(&mut stderr, &mut err_bytes), if stderr.is_some() => Event::Err(bytes),
                result = child.wait(), if status.is_none() => Event::Exit(result),
                _ = options.cancel.cancelled(), if reason.is_none() => Event::Cancel,
                _ = sleep_until(deadline), if reason.is_none() => Event::Deadline,
                _ = sleep_until(force_at), if reason.is_some() => Event::Force,
            };
            let is_error = matches!(&event, Event::Err(_));
            let failure = match event {
                Event::Cancel => Some(Error::cancelled()),
                Event::Deadline => Some(Error::retryable(
                    "TIMEOUT",
                    "The provider timed out. Check your connection and retry.",
                )),
                Event::Force => {
                    terminate_tree(&mut child, pid, true).await;
                    if status.is_none() {
                        let _ = child.wait().await;
                    }
                    break;
                }
                Event::Exit(result) => match result {
                    Ok(value) => {
                        status = Some(value);
                        None
                    }
                    Err(error) => Some(Error::from(error)),
                },
                Event::Out(result) | Event::Err(result) => match result {
                    Ok(0) => {
                        if is_error {
                            stderr = None;
                        } else {
                            stdout = None;
                        }
                        None
                    }
                    Ok(size) if reason.is_none() => {
                        count = count.saturating_add(size);
                        if count > options.max_output {
                            Some(Error::new(
                                "OUTPUT_LIMIT",
                                "Tool output exceeded the safety limit. Resolve a smaller collection.",
                            ))
                        } else if is_error {
                            err.receive(&err_bytes[..size], &options.on_line).err()
                        } else {
                            out.receive(&out_bytes[..size], &options.on_line).err()
                        }
                    }
                    Ok(_) => None,
                    Err(error) => {
                        if is_error {
                            stderr = None;
                        } else {
                            stdout = None;
                        }
                        Some(Error::from(error))
                    }
                },
            };
            if reason.is_none()
                && let Some(failure) = failure
            {
                reason = Some(failure);
                terminate_tree(&mut child, pid, false).await;
                force_at = Instant::now() + Duration::from_secs(2);
            }
        }
        let stdout = out.finish(&options.on_line);
        let stderr = err.finish(&options.on_line);
        if reason.is_none() {
            reason = stdout
                .as_ref()
                .err()
                .or_else(|| stderr.as_ref().err())
                .cloned();
        }
        let stdout = stdout.unwrap_or_default();
        let stderr = stderr.unwrap_or_default();
        let detail = if stderr.is_empty() { &stdout } else { &stderr };
        if let Some(mut failure) = reason {
            if failure.code == "TIMEOUT" && !detail.trim().is_empty() {
                failure.message.push_str(&format!(
                    " Recent tool output: {}",
                    tail(&redact(detail), 800)
                ));
            }
            return Err(failure);
        }
        if !status.is_some_and(|value| value.success()) {
            let detail = tail(&redact(detail), 2000).trim().to_string();
            let lower = detail.to_lowercase();
            let restricted = [
                "private",
                "unavailable",
                "not available",
                "copyright",
                "drm",
                "sign in",
                "login required",
                "403",
                "404",
                "unsupported url",
                "no video formats",
            ]
            .iter()
            .any(|text| lower.contains(text));
            let code = status
                .and_then(|value| value.code())
                .map_or_else(|| "signal".to_string(), |value| value.to_string());
            return Err(Error {
                code: if restricted {
                    "UNAVAILABLE".into()
                } else {
                    "TOOL_FAILED".into()
                },
                message: format!(
                    "Tool failed ({code}). {}",
                    if detail.is_empty() {
                        "Run musicdl doctor to check dependencies."
                    } else {
                        &detail
                    }
                ),
                retryable: !restricted,
            });
        }
        Ok(RunResult { stdout, stderr })
    }
}
