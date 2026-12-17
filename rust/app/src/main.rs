use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    ExitCode::from(musicdl::native_cli::run(std::env::args_os().collect()).await)
}
