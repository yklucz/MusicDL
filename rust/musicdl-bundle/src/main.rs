use musicdl_bundle::{self as bundle, WindowsArch};
use std::{
    ffi::OsString,
    io::{self, Result},
    path::{Path, PathBuf},
    process::ExitCode,
};

fn error(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

fn pack(args: &[OsString]) -> Result<()> {
    let [stub, version, output, x64, arm64] = args else {
        return Err(error(
            "Usage: musicdl-bundle pack <stub.exe> <version> <output.exe> <x64-dir|-> <arm64-dir|->",
        ));
    };
    let version = version
        .to_str()
        .ok_or_else(|| error("Invalid bundle version."))?;
    let inputs = [(WindowsArch::X64, x64), (WindowsArch::Arm64, arm64)]
        .into_iter()
        .filter(|(_, path)| *path != "-")
        .map(|(arch, path)| (arch, PathBuf::from(path)))
        .collect::<Vec<_>>();
    bundle::pack(Path::new(stub), version, Path::new(output), &inputs)
}

#[cfg(windows)]
fn native_arch() -> Result<WindowsArch> {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};
    let (mut process, mut machine) = (0, 0);
    // SAFETY: the pseudo-handle is valid, and both outputs point to live u16 values.
    if unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut machine) } == 0 {
        return Err(io::Error::last_os_error());
    }
    WindowsArch::from_machine(machine)
}

#[cfg(windows)]
fn install(package: &Path) -> Result<()> {
    use std::process::{Command, Stdio};
    let arch = native_arch()?;
    println!("Installing MusicDL for Windows {}…", arch.name());
    let stage = tempfile::tempdir()?;
    let version = bundle::unpack(package, arch, stage.path())?;
    let app = stage.path().join(bundle::APP);
    let detected = Command::new(&app).arg("--version").output()?;
    if !detected.status.success()
        || String::from_utf8_lossy(&detected.stdout).trim() != version.to_string()
    {
        return Err(error(
            "The bundled MusicDL executable reports the wrong version.",
        ));
    }
    let status = Command::new(app)
        .args(["setup", "--release", "--no-system", "--bundled"])
        .env_remove("PROCESSOR_ARCHITEW6432")
        .env(
            "PROCESSOR_ARCHITECTURE",
            match arch {
                WindowsArch::X64 => "AMD64",
                WindowsArch::Arm64 => "ARM64",
            },
        )
        .stdin(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(error(format!(
            "MusicDL setup failed ({status}). See the setup output for details."
        )));
    }
    Ok(())
}

#[cfg(not(windows))]
fn install(_: &Path) -> Result<()> {
    Err(error("This installer requires Windows x64 or ARM64."))
}

#[cfg(windows)]
fn show_result(result: &Result<()>) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_ICONINFORMATION};
    match result {
        Ok(()) => show_message(
            "MusicDL is ready. Open a new terminal and run musicdl.",
            MB_ICONINFORMATION,
        ),
        Err(error) => show_message(&error.to_string(), MB_ICONERROR),
    }
}

#[cfg(windows)]
fn show_message(message: &str, icon: u32) {
    use std::ptr::null_mut;
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_OK, MessageBoxW};
    let body: Vec<_> = message.encode_utf16().chain([0]).collect();
    let title: Vec<_> = "MusicDL Setup".encode_utf16().chain([0]).collect();
    // SAFETY: both UTF-16 strings are NUL terminated and held until the call returns.
    unsafe { MessageBoxW(null_mut(), body.as_ptr(), title.as_ptr(), MB_OK | icon) };
}

fn run(args: &[OsString]) -> Result<()> {
    match args {
        [command, rest @ ..] if command == "pack" => pack(rest),
        [command, path] if command == "version" => {
            println!("{}", bundle::version(Path::new(path))?);
            Ok(())
        }
        [flag] if flag == "--version" => {
            println!("{}", bundle::version(&std::env::current_exe()?)?);
            Ok(())
        }
        [] => install(&std::env::current_exe()?),
        [command, release] if command == "setup" && release == "--release" => {
            install(&std::env::current_exe()?)
        }
        [command, release, offline]
            if command == "setup" && release == "--release" && offline == "--no-system" =>
        {
            install(&std::env::current_exe()?)
        }
        _ => Err(error(
            "Open MusicDL Setup to install, or pass --version to print the bundled version.",
        )),
    }
}

fn main() -> ExitCode {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let result = run(&args);
    #[cfg(windows)]
    if args.is_empty() {
        show_result(&result);
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("MusicDL: {error}");
            ExitCode::FAILURE
        }
    }
}
