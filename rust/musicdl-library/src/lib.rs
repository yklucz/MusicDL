#![forbid(unsafe_code)]

pub mod devices;
pub mod library;
pub mod playlists;

use musicdl_core::error::{Error, Result};
use std::{
    fs::OpenOptions,
    io,
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};
use tokio_util::sync::CancellationToken;

pub fn check_cancel(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err(Error::cancelled())
    } else {
        Ok(())
    }
}

pub fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub fn mtime_ms(metadata: &std::fs::Metadata) -> Result<f64> {
    Ok(system_time_ms(metadata.modified()?))
}

fn system_time_ms(time: std::time::SystemTime) -> f64 {
    // Preserve the seconds-then-nanoseconds arithmetic used by the original
    // index. Rounding seconds first can lose one bit and trigger a fresh download.
    let (seconds, nanos) = match time.duration_since(UNIX_EPOCH) {
        Ok(value) => (value.as_secs() as f64, value.subsec_nanos()),
        Err(value) => {
            let earlier = value.duration();
            let seconds = -(earlier.as_secs() as f64);
            match earlier.subsec_nanos() {
                0 => (seconds, 0),
                nanos => (seconds - 1.0, 1_000_000_000 - nanos),
            }
        }
    };
    seconds * 1_000.0 + f64::from(nanos) / 1_000_000.0
}

pub fn trim_js(value: &str) -> &str {
    value.trim_matches(|ch| {
        matches!(ch, '\u{9}'..='\u{d}' | ' ' | '\u{a0}' | '\u{1680}' |
        '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' |
        '\u{3000}' | '\u{feff}')
    })
}

pub fn relative_path(path: &Path, base: &Path) -> PathBuf {
    let target: Vec<_> = path.components().collect();
    let from: Vec<_> = base.components().collect();
    let same_component = |left: &Component<'_>, right: &Component<'_>| {
        if cfg!(windows) {
            left.as_os_str().to_string_lossy().to_lowercase()
                == right.as_os_str().to_string_lossy().to_lowercase()
        } else {
            left == right
        }
    };
    if target
        .first()
        .zip(from.first())
        .is_none_or(|(a, b)| !same_component(a, b))
    {
        return path.to_path_buf();
    }
    let common = target
        .iter()
        .zip(&from)
        .take_while(|(a, b)| same_component(a, b))
        .count();
    let mut output = PathBuf::new();
    for part in &from[common..] {
        if matches!(part, Component::Normal(_) | Component::ParentDir) {
            output.push("..");
        }
    }
    for part in &target[common..] {
        output.push(part.as_os_str());
    }
    output
}

pub async fn copy_exclusive(source: &Path, destination: &Path) -> Result<()> {
    let source = source.to_path_buf();
    let destination = destination.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut reader = std::fs::File::open(&source)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut writer = options.open(&destination)?;
        let result = io::copy(&mut reader, &mut writer).and_then(|_| {
            writer.sync_all()?;
            std::fs::set_permissions(&destination, reader.metadata()?.permissions())
        });
        if let Err(error) = result {
            drop(writer);
            let _ = std::fs::remove_file(&destination);
            return Err(Error::from(error));
        }
        Ok(())
    })
    .await
    .map_err(|error| Error::new("IO", error.to_string()))?
}

pub async fn publish(source: &Path, destination: &Path) -> Result<()> {
    let source = source.to_path_buf();
    let destination = destination.to_path_buf();
    tokio::task::spawn_blocking(move || {
        musicdl_core::safety::publish_exclusive(&source, &destination)
    })
    .await
    .map_err(|error| Error::new("IO", error.to_string()))?
}

pub async fn publish_staged(source: &Path, destination: &Path) -> Result<()> {
    let source = source.to_path_buf();
    let destination = destination.to_path_buf();
    tokio::task::spawn_blocking(move || {
        musicdl_core::safety::place_exclusive(&source, &destination)
    })
    .await
    .map_err(|error| Error::new("IO", error.to_string()))?
}

pub async fn write_exclusive(path: &Path, text: &str) -> Result<()> {
    let path = path.to_path_buf();
    let text = text.to_owned();
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })
    .await
    .map_err(|error| Error::new("IO", error.to_string()))?
}

#[cfg(test)]
mod timestamp_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn reuses_legacy_submillisecond_stat_timestamp() {
        // Node's fs stat converts separate tv_sec and tv_nsec fields to milliseconds.
        let time = UNIX_EPOCH + Duration::new(1_796_976_082, 600);
        assert_eq!(system_time_ms(time), 1_796_976_082_000.000_5);
        assert_eq!(
            system_time_ms(UNIX_EPOCH - Duration::from_millis(675)),
            -675.0
        );
    }
}
