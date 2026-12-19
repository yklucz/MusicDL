use crate::Options;
use musicdl_core::{
    error::{Error, Result},
    safety::{expand_path, home_dir, redact},
};
use reqwest::blocking::Client;
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, IsTerminal, Read, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Output, Stdio},
    time::Duration,
};

pub(crate) fn fail(message: impl Into<String>) -> Error {
    Error::new("SETUP", message)
}
pub(crate) fn text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| fail("Installation paths must be valid Unicode."))
}
pub(crate) fn suffix(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}
pub(crate) fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}
pub(crate) fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
pub(crate) fn valid_path(path: &Path) -> Result<()> {
    if text(path)?.chars().any(|c| ['\r', '\n', '\0'].contains(&c)) {
        return Err(fail("Unsupported newline or NUL in installation path."));
    }
    Ok(())
}
pub(crate) fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            _ => out.push(c.as_os_str()),
        }
    }
    out
}

pub(crate) struct Context {
    pub options: Options,
    pub home: PathBuf,
    pub bin: PathBuf,
    pub path: OsString,
    pub platform: &'static str,
    pub arch: String,
    pub release: Option<semver::Version>,
}
impl Context {
    pub fn new(mut options: Options, release: Option<semver::Version>) -> Result<Self> {
        options.root = normal_path(fs::canonicalize(options.root)?);
        valid_path(&options.root)?;
        let home = home_dir()?;
        let platform = std::env::consts::OS;
        if !["macos", "linux", "windows"].contains(&platform) {
            return Err(fail("MusicDL supports macOS, Linux and native Windows."));
        }
        let arch = native_arch(platform)?;
        let bin = std::env::var_os("MUSICDL_BIN_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                if platform == "windows" {
                    home.join("AppData/Local/MusicDL/bin")
                } else {
                    home.join(".local/bin")
                }
            });
        let bin = expand_path(bin)?;
        valid_path(&bin)?;
        let tools = tools_path(&options.root, release.is_some());
        let mut paths = vec![
            tools.join("deno"),
            tools.join("ytdlp").join(if platform == "windows" {
                "Scripts"
            } else {
                "bin"
            }),
        ];
        if platform == "macos" {
            paths.extend([
                PathBuf::from("/opt/homebrew/bin"),
                PathBuf::from("/usr/local/bin"),
            ]);
        }
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let path = std::env::join_paths(paths).map_err(|e| fail(e.to_string()))?;
        Ok(Self {
            options,
            home,
            bin,
            path,
            platform,
            arch,
            release,
        })
    }
    pub fn readonly(&self) -> bool {
        self.options.check || self.options.dry_run
    }
    pub fn tools(&self) -> PathBuf {
        tools_path(&self.options.root, self.release.is_some())
    }
    pub fn managed(&self) -> PathBuf {
        self.options.root.join(".tools/musicdl")
    }
    pub fn python_bin(&self) -> PathBuf {
        self.tools()
            .join("ytdlp")
            .join(if self.platform == "windows" {
                "Scripts"
            } else {
                "bin"
            })
    }
    pub fn command(&self, program: impl AsRef<OsStr>, args: &[String]) -> Command {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .env_remove("MUSICDL_SPOTIFY_TOKEN")
            .current_dir(&self.options.root)
            .env("PATH", &self.path)
            .env("UV_PYTHON_INSTALL_DIR", self.tools().join("python"))
            .env("UV_CACHE_DIR", self.tools().join("uv-cache"))
            .env("UV_PYTHON_BIN_DIR", self.tools().join("python-bin"))
            .env("PYTHONDONTWRITEBYTECODE", "1");
        cmd
    }
    pub fn output(&self, program: impl AsRef<OsStr>, args: &[&str]) -> Result<Output> {
        Ok(self
            .command(
                program,
                &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )
            .output()?)
    }
    pub fn available(&self, program: impl AsRef<OsStr>, args: &[&str]) -> bool {
        self.output(program, args).is_ok_and(|o| o.status.success())
    }
    pub fn require(&self, program: impl AsRef<OsStr>, args: &[String]) -> Result<()> {
        let status = self
            .command(program, args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()?;
        if !status.success() {
            return Err(fail(format!(
                "Setup command failed ({status}); correct the prerequisite and rerun."
            )));
        }
        Ok(())
    }
    pub fn capture(&self, program: impl AsRef<OsStr>, args: &[&str]) -> Result<String> {
        let out = self.output(program, args)?;
        if !out.status.success() {
            return Err(fail(format!(
                "Tool check failed: {}",
                redact(&String::from_utf8_lossy(&out.stderr))
            )));
        }
        Ok(format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
    }
    pub fn powershell(&self, script: &str) -> Result<String> {
        self.capture(
            "powershell.exe",
            &["-NoProfile", "-NonInteractive", "-Command", script],
        )
    }
    pub fn target(&self) -> String {
        format!(
            "{}-{}",
            self.arch,
            match self.platform {
                "macos" => "apple-darwin",
                "windows" => "pc-windows-msvc",
                _ => "unknown-linux-gnu",
            }
        )
    }
}

fn tools_path(root: &Path, release: bool) -> PathBuf {
    let tools = root.join(".tools");
    if release {
        tools.join(crate::install::toolset())
    } else {
        tools
    }
}

pub(crate) fn normal_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(tail) = text.strip_prefix("\\\\?\\UNC\\") {
            return PathBuf::from(format!("\\\\{tail}"));
        }
        if let Some(tail) = text.strip_prefix("\\\\?\\") {
            return PathBuf::from(tail);
        }
    }
    path
}
pub(crate) fn native_arch(platform: &str) -> Result<String> {
    let compiled = std::env::consts::ARCH;
    let native = if platform == "windows" {
        std::env::var("PROCESSOR_ARCHITEW6432")
            .or_else(|_| std::env::var("PROCESSOR_ARCHITECTURE"))
            .unwrap_or_else(|_| compiled.into())
            .to_ascii_lowercase()
    } else if platform == "macos"
        && Command::new("sysctl")
            .args(["-n", "hw.optional.arm64"])
            .output()
            .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "1")
    {
        "arm64".into()
    } else {
        compiled.into()
    };
    let arch = match native.as_str() {
        "aarch64" | "arm64" => "aarch64",
        "x86_64" | "amd64" | "x64" => "x86_64",
        _ => return Err(fail("Native x64 or ARM64 is required.")),
    };
    if arch != compiled {
        return Err(fail(format!(
            "Use native {arch} MusicDL; this binary targets {compiled}."
        )));
    }
    Ok(arch.into())
}
pub(crate) fn consent(message: &str) -> Result<bool> {
    println!("{message}");
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Ok(false);
    }
    print!("Continue? [y/N] ");
    io::stdout().flush()?;
    let mut reply = String::new();
    io::stdin().read_line(&mut reply)?;
    Ok(matches!(
        reply.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}
pub(crate) fn checksum_entry(body: &str, name: &str) -> Result<String> {
    fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
        let (label, value) = line.split_once(':')?;
        (label.trim() == key).then_some(value.trim())
    }

    let mut lines = body.lines().map(str::trim).filter(|line| !line.is_empty());
    let hash = match (lines.next(), lines.next(), lines.next(), lines.next()) {
        (Some(line), None, None, None) => {
            let mut words = line.split_whitespace();
            match (words.next(), words.next(), words.next()) {
                (hash, None, None) => hash,
                (hash, Some(file), None) if file.trim_start_matches('*') == name => hash,
                _ => None,
            }
        }
        // Deno's Windows release uses PowerShell Get-FileHash output.
        (Some(algorithm), Some(hash), Some(path), None)
            if field(algorithm, "Algorithm") == Some("SHA256")
                && field(path, "Path").and_then(|path| path.rsplit(['/', '\\']).next())
                    == Some(name) =>
        {
            field(hash, "Hash")
        }
        _ => None,
    };
    hash.filter(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| fail(format!("Missing or ambiguous SHA256 entry for {name}.")))
}
pub(crate) fn download(url: &str) -> Result<Vec<u8>> {
    if !url.starts_with("https://") {
        return Err(fail("Installer downloads require HTTPS."));
    }
    let client = Client::builder()
        .timeout(Duration::from_secs(120))
        .https_only(true)
        .user_agent("MusicDL-installer")
        .build()
        .map_err(|e| fail(e.to_string()))?;
    let mut response = client
        .get(url)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| fail(format!("Download failed: {e}")))?;
    const MAX: u64 = 256 * 1024 * 1024;
    if response.content_length().is_some_and(|n| n > MAX) {
        return Err(fail("Installer archive exceeds 256 MiB."));
    }
    let mut bytes = Vec::new();
    response.by_ref().take(MAX + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX {
        return Err(fail("Installer archive exceeds 256 MiB."));
    }
    Ok(bytes)
}
pub(crate) fn verified(url: &str, name: &str, checksum_suffix: &str) -> Result<Vec<u8>> {
    let checksum = String::from_utf8(download(&format!("{url}{checksum_suffix}"))?)
        .map_err(|_| fail("Invalid checksum text."))?;
    let expected = checksum_entry(&checksum, name)?;
    let body = download(url)?;
    check_digest(name, &body, &expected)?;
    Ok(body)
}

fn check_digest(name: &str, body: &[u8], expected: &str) -> Result<()> {
    if format!("{:x}", Sha256::digest(body)) != expected {
        return Err(fail(format!(
            "SHA256 verification failed for {name}; nothing was installed."
        )));
    }
    Ok(())
}
pub(crate) fn executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    let _ = path;
    Ok(())
}
pub(crate) fn zip_binary(bytes: Vec<u8>, name: &str, destination: &Path) -> Result<()> {
    let mut archive =
        zip::ZipArchive::new(io::Cursor::new(bytes)).map_err(|e| fail(e.to_string()))?;
    let mut entry = archive.by_name(name).map_err(|e| fail(e.to_string()))?;
    if entry.size() > 512 * 1024 * 1024
        || entry.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000)
    {
        return Err(fail("Unsafe executable archive member."));
    }
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    io::copy(&mut entry, &mut out)?;
    executable(destination)
}
pub(crate) fn atomic_write(path: &Path, body: &[u8], mode: u32) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| fail("Installation target has no parent."))?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(body)?;
    temp.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
    }
    let _ = mode;
    temp.persist(path).map_err(|e| fail(e.error.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_changed_release_bytes() {
        let name = "musicdl-test";
        let hash = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert!(check_digest(name, b"hello", hash).is_ok());
        assert!(check_digest(name, b"Hello", hash).is_err());
    }
    #[test]
    fn checksum_requires_exact_artifact() {
        assert!(checksum_entry(&format!("{}  uv.zip", "a".repeat(64)), "uv.zip").is_ok());
        assert!(checksum_entry(&format!("{}  other.zip", "a".repeat(64)), "uv.zip").is_err());
        assert!(checksum_entry("bad uv.zip", "uv.zip").is_err());
    }

    #[test]
    fn windows_deno_checksum_requires_one_sha256_for_the_requested_archive() {
        let name = "deno-x86_64-pc-windows-msvc.zip";
        let hash = "CBA84B26E0DF5AE7F74FC66B86A95B866872A86292EBD84FA1E959927EDD93BF";
        let body = format!(
            "\r\nAlgorithm : SHA256\r\nHash      : {hash}\r\nPath      : C:\\release\\{name}\r\n\r\n"
        );
        assert_eq!(
            checksum_entry(&body, name).unwrap(),
            hash.to_ascii_lowercase()
        );
        assert!(checksum_entry(&body, "other.zip").is_err());
        assert!(checksum_entry(&body.replace("SHA256", "SHA512"), name).is_err());
        assert!(checksum_entry(&body.replace(hash, "bad hash"), name).is_err());
        assert!(checksum_entry(&body.repeat(2), name).is_err());
    }
}
