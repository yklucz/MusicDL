//! Portable Windows payloads. A setup executable is a bootstrap followed by a ZIP.
#![forbid(unsafe_code)]
use semver::Version;
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read, Result, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

pub const APP: &str = "musicdl.exe";
const NOTICE: &str = "third-party-notices.zip";
const REQUIRED: &[&str] = &[
    APP,
    NOTICE,
    "tools/ffmpeg.exe",
    "tools/ffprobe.exe",
    "tools/yt-dlp.exe",
    "tools/deno.exe",
    "tools/_internal/base_library.zip",
    "tools/_internal/THIRD_PARTY_LICENSES.txt",
    "tools/_internal/yt_dlp_ejs/yt/solver/core.min.js",
    "tools/_internal/yt_dlp_ejs/yt/solver/lib.min.js",
];
const VERSION: &str = "musicdl-bundle-version";
const FILE_LIMIT: u64 = 256 * 1024 * 1024;
const PAYLOAD_LIMIT: u64 = 512 * 1024 * 1024;
const MAX_FILES: usize = 512;
const RUNTIME: &str = "tools/_internal";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowsArch {
    X64,
    Arm64,
}

impl WindowsArch {
    pub fn from_machine(machine: u16) -> Result<Self> {
        match machine {
            0x8664 => Ok(Self::X64),
            0xaa64 => Ok(Self::Arm64),
            _ => Err(fail("MusicDL requires Windows x64 or ARM64.")),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::X64 => "x86_64",
            Self::Arm64 => "aarch64",
        }
    }
}

fn fail(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn stable_version(version: &str) -> Result<Version> {
    let version = Version::parse(version).map_err(|_| fail("Invalid MusicDL version."))?;
    if !version.pre.is_empty() || !version.build.is_empty() {
        return Err(fail("Expected a stable MusicDL version."));
    }
    Ok(version)
}

fn zip_error(error: zip::result::ZipError) -> io::Error {
    fail(format!("Invalid MusicDL bundle: {error}"))
}

fn pe_machine(path: &Path) -> Result<u16> {
    let mut file = File::open(path)?;
    let mut header = [0; 64];
    file.read_exact(&mut header)?;
    let offset = u32::from_le_bytes(header[60..64].try_into().expect("PE offset"));
    if !header.starts_with(b"MZ") || offset < 64 {
        return Err(fail(format!(
            "Invalid Windows executable: {}",
            path.display()
        )));
    }
    file.seek(SeekFrom::Start(offset.into()))?;
    let mut pe = [0; 6];
    file.read_exact(&mut pe)?;
    if !pe.starts_with(b"PE\0\0") {
        return Err(fail(format!(
            "Invalid Windows executable: {}",
            path.display()
        )));
    }
    Ok(u16::from_le_bytes([pe[4], pe[5]]))
}

fn allowed(name: &str) -> bool {
    REQUIRED.contains(&name)
        || name
            .strip_prefix("tools/_internal/")
            .is_some_and(|path| path.len() <= 180 && path.split('/').all(windows_component))
        || name
            .strip_prefix("tools/")
            .and_then(|file| file.strip_suffix(".dll"))
            .and_then(|stem| stem.rsplit_once('-'))
            .is_some_and(|(library, version)| {
                [
                    "avcodec",
                    "avdevice",
                    "avfilter",
                    "avformat",
                    "avutil",
                    "swresample",
                    "swscale",
                ]
                .contains(&library)
                    && !version.is_empty()
                    && version.bytes().all(|byte| byte.is_ascii_digit())
            })
}

fn windows_component(component: &str) -> bool {
    if component.is_empty()
        || component.starts_with('.')
        || component.ends_with('.')
        || !component
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte))
    {
        return false;
    }
    let stem = component
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && matches!(stem.as_bytes()[3], b'1'..=b'9');
    !device
}

fn runtime_files(root: &Path, directory: &str, names: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(root.join(directory))? {
        let entry = entry?;
        let name = format!("{directory}/{}", entry.file_name().to_string_lossy());
        if !allowed(&name) || names.len() >= MAX_FILES {
            return Err(fail(format!("Unexpected yt-dlp runtime member: {name}")));
        }
        if entry.file_type()?.is_dir() {
            runtime_files(root, &name, names)?;
        } else {
            names.push(name);
        }
    }
    Ok(())
}

fn regular_file(path: &Path) -> Result<u64> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.len() > FILE_LIMIT {
        return Err(fail(format!("Invalid bundle file: {}", path.display())));
    }
    Ok(metadata.len())
}

pub fn files(root: &Path, arch: WindowsArch) -> Result<Vec<String>> {
    let tools = root.join("tools");
    if !fs::symlink_metadata(&tools)?.is_dir() {
        return Err(fail("Expected a regular tools directory in the bundle."));
    }
    let mut names = vec![APP.to_owned(), NOTICE.to_owned()];
    for entry in fs::read_dir(tools)? {
        let entry = entry?;
        let name = format!("tools/{}", entry.file_name().to_string_lossy());
        if name == RUNTIME && entry.file_type()?.is_dir() {
            runtime_files(root, RUNTIME, &mut names)?;
            continue;
        }
        if !allowed(&name) {
            return Err(fail(format!("Unexpected Windows bundle file: {name}")));
        }
        names.push(name);
    }
    if !REQUIRED
        .iter()
        .all(|name| names.iter().any(|found| found == name))
    {
        return Err(fail(
            "The Windows bundle is missing one or more required tools.",
        ));
    }
    let mut total = 0;
    let mut unique = BTreeSet::new();
    for name in &names {
        let path = root.join(name);
        let size = regular_file(&path)?;
        total += size;
        let lower = name.to_ascii_lowercase();
        if !unique.insert(lower.clone()) || (size == 0 && REQUIRED.contains(&name.as_str())) {
            return Err(fail(format!("Invalid Windows bundle file: {name}")));
        }
        if [".exe", ".dll", ".pyd"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
            && WindowsArch::from_machine(pe_machine(&path)?)? != arch
        {
            return Err(fail(format!("Wrong Windows architecture for {name}.")));
        }
    }
    if total > PAYLOAD_LIMIT || names.len() > MAX_FILES {
        return Err(fail("Windows bundle exceeds the unpacked size limit."));
    }
    names.sort();
    Ok(names)
}

pub fn pack(
    bootstrap: &Path,
    version: &str,
    output: &Path,
    inputs: &[(WindowsArch, PathBuf)],
) -> Result<()> {
    let version = stable_version(version)?;
    if pe_machine(bootstrap)? != 0x014c {
        return Err(fail(
            "The Windows setup bootstrap must be an x86 executable.",
        ));
    }
    if inputs.is_empty() || inputs.len() > 2 || (inputs.len() == 2 && inputs[0].0 == inputs[1].0) {
        return Err(fail(
            "Supply one payload per included Windows architecture.",
        ));
    }
    let mut archive = ZipWriter::new(tempfile::tempfile()?);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    archive.start_file(VERSION, options).map_err(zip_error)?;
    archive.write_all(version.to_string().as_bytes())?;
    for (arch, root) in inputs {
        for name in files(root, *arch)? {
            archive
                .start_file(format!("{}/{name}", arch.name()), options)
                .map_err(zip_error)?;
            io::copy(&mut File::open(root.join(name))?, &mut archive)?;
        }
    }
    let mut archive = archive.finish().map_err(zip_error)?;
    archive.rewind()?;
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    io::copy(&mut File::open(bootstrap)?, staged.as_file_mut())?;
    io::copy(&mut archive, staged.as_file_mut())?;
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(output)
        .map_err(|error| error.error)?;
    Ok(())
}

fn open(path: &Path) -> Result<ZipArchive<File>> {
    ZipArchive::new(File::open(path)?).map_err(zip_error)
}

fn read_version(archive: &mut ZipArchive<File>) -> Result<Version> {
    let entry = archive.by_name(VERSION).map_err(zip_error)?;
    let mut version = String::new();
    entry.take(128).read_to_string(&mut version)?;
    stable_version(&version)
}

pub fn version(path: &Path) -> Result<Version> {
    read_version(&mut open(path)?)
}

pub fn unpack(path: &Path, arch: WindowsArch, directory: &Path) -> Result<Version> {
    let mut archive = open(path)?;
    let version = read_version(&mut archive)?;
    if archive.len() > MAX_FILES * 2 + 1 {
        return Err(fail("Windows installer contains too many files."));
    }
    let mut names = BTreeSet::new();
    let mut total = 0;
    let prefix = format!("{}/", arch.name());
    fs::create_dir(directory.join("tools"))?;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(zip_error)?;
        let entry_name = entry.name().map_err(zip_error)?;
        let Some(name) = entry_name.strip_prefix(&prefix) else {
            continue;
        };
        let name = name.to_owned();
        let size = entry.size();
        total = u64::saturating_add(total, size);
        if !allowed(&name)
            || !entry.is_file()
            || size > FILE_LIMIT
            || total > PAYLOAD_LIMIT
            || !names.insert(name.to_ascii_lowercase())
        {
            return Err(fail(format!("Unsafe Windows bundle member: {name}")));
        }
        let path = directory.join(&name);
        fs::create_dir_all(path.parent().expect("bundle file has a parent"))?;
        let mut file = File::create_new(path)?;
        if io::copy(&mut entry.by_ref().take(size + 1), &mut file)? != size {
            return Err(fail(format!("Incomplete Windows bundle member: {name}")));
        }
    }
    if names.is_empty() {
        return Err(fail(format!(
            "This installer has no {} payload.",
            arch.name()
        )));
    }
    files(directory, arch)?;
    Ok(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pe(path: &Path, machine: u16) -> io::Result<()> {
        let mut bytes = [0; 70];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[60] = 64;
        bytes[64..68].copy_from_slice(b"PE\0\0");
        bytes[68..].copy_from_slice(&machine.to_le_bytes());
        fs::write(path, bytes)
    }

    #[test]
    fn one_installer_extracts_only_the_requested_native_payload() -> Result<()> {
        let work = tempfile::tempdir()?;
        let bootstrap = work.path().join("stub.exe");
        pe(&bootstrap, 0x014c)?;
        let output = work.path().join("setup.exe");
        let mut inputs = Vec::new();
        for machine in [0x8664, 0xaa64] {
            let arch = WindowsArch::from_machine(machine)?;
            let root = work.path().join(arch.name());
            fs::create_dir_all(root.join("tools"))?;
            for name in REQUIRED {
                let path = root.join(name);
                fs::create_dir_all(path.parent().unwrap())?;
                pe(&path, machine)?;
            }
            fs::write(root.join("tools/_internal/py.typed"), [])?;
            pe(&root.join("tools/avcodec-62.dll"), machine)?;
            inputs.push((arch, root));
        }
        pack(&bootstrap, "1.0.8", &output, &inputs)?;
        assert_eq!(version(&output)?, Version::new(1, 0, 8));
        for (arch, root) in inputs {
            let target = tempfile::tempdir()?;
            assert_eq!(unpack(&output, arch, target.path())?, Version::new(1, 0, 8));
            for name in files(&root, arch)? {
                assert_eq!(
                    fs::read(root.join(&name))?,
                    fs::read(target.path().join(name))?
                );
            }
        }
        Ok(())
    }

    #[test]
    fn archive_cannot_write_outside_the_bundle_directory() -> Result<()> {
        let work = tempfile::tempdir()?;
        let output = work.path().join("setup.exe");
        let mut archive = ZipWriter::new(File::create(&output)?);
        let options = SimpleFileOptions::default();
        archive.start_file(VERSION, options).map_err(zip_error)?;
        archive.write_all(b"1.0.8")?;
        archive
            .start_file("x86_64/tools/_internal/../../../outside", options)
            .map_err(zip_error)?;
        archive.write_all(b"unexpected")?;
        archive.finish().map_err(zip_error)?;
        let target = work.path().join("payload");
        fs::create_dir(&target)?;
        assert!(unpack(&output, WindowsArch::X64, &target).is_err());
        assert!(!work.path().join("outside").exists());
        Ok(())
    }
}
