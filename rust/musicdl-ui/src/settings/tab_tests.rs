use crate::{Dashboard, Tab};
use crate::{broker::UiEvent, dashboard::DownloadSnapshot};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use musicdl_core::{
    error::Result,
    settings::{AppPaths, defaults, load_settings},
    store::Store,
};
use musicdl_engine::MusicDL;
use musicdl_media::process::{RunOptions, RunResult, Runner};
use ratatui::{Terminal, backend::TestBackend};
use std::{path::Path, sync::Arc, time::Duration};

#[derive(Default)]
struct FixtureRunner {
    gate: Option<Arc<tokio::sync::Semaphore>>,
    started: Option<Arc<tokio::sync::Notify>>,
}

#[async_trait::async_trait]
impl Runner for FixtureRunner {
    async fn run(&self, _: &str, args: &[String], _: RunOptions) -> Result<RunResult> {
        if let Some(started) = &self.started {
            started.notify_one();
        }
        if let Some(gate) = &self.gate {
            let _permit = gate.acquire().await.unwrap();
        }
        let stdout = if args.iter().any(|arg| arg == "--help") {
            "--no-playlist --yes-playlist --dump-single-json --flat-playlist --progress-template \
             --no-overwrites --ignore-config --js-runtimes --no-js-runtimes"
        } else if args.iter().any(|arg| arg == "-encoders") {
            "libmp3lame libopus aac flac"
        } else {
            "Fixture tool"
        };
        Ok(RunResult {
            stdout: stdout.into(),
            ..RunResult::default()
        })
    }
}

fn fixture(root: &Path) -> Result<(Dashboard, Arc<MusicDL>)> {
    fixture_with_runner(root, FixtureRunner::default())
}

fn fixture_with_runner(root: &Path, runner: FixtureRunner) -> Result<(Dashboard, Arc<MusicDL>)> {
    let paths = AppPaths {
        config: root.into(),
        state: root.into(),
        settings: root.join("config.json"),
        database: root.join("musicdl.sqlite"),
        staging: root.join("staging"),
        lock: root.join("worker.lock"),
    };
    let store = Store::open(&paths.database)?;
    let app = MusicDL::new(defaults(root), paths, store, Arc::new(runner));
    Ok((Dashboard::new(app.clone(), Tab::Downloads)?, app))
}

fn press(dashboard: &mut Dashboard, code: KeyCode) {
    assert!(!dashboard.handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE))));
}

fn render(dashboard: &Dashboard, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| dashboard.render(frame)).unwrap();
    let screen = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| screen.cell((x, y)).unwrap().symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn wait_for_action(dashboard: &mut Dashboard) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while dashboard.is_busy() {
            dashboard.pump().await;
        }
    })
    .await
    .expect("Settings action should finish");
}

#[tokio::test]
async fn an_older_dashboard_refresh_cannot_reenable_discord() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (mut dashboard, app) = fixture(root.path())?;
    assert!(dashboard.snapshot.settings.discord_presence);

    let pending_refresh = UiEvent::Snapshot(Ok(DownloadSnapshot::default()));
    app.update_config(serde_json::json!({"discordPresence": false}))?;
    let saved = app.settings()?;
    dashboard
        .broker
        .events
        .send(UiEvent::SettingsSaved(Ok(saved)))
        .ok()
        .unwrap();
    dashboard.broker.events.send(pending_refresh).ok().unwrap();
    dashboard.process_pending();
    assert!(!dashboard.snapshot.settings.discord_presence);
    assert!(!load_settings(&app.paths)?.discord_presence);
    dashboard.shutdown().await?;
    app.close().await
}

#[tokio::test]
async fn settings_is_a_tab_with_inline_editing_and_saved_values() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (mut dashboard, app) = fixture(root.path())?;
    dashboard.handle(Event::Paste("Saved input".into()));
    press(&mut dashboard, KeyCode::F(4));
    assert_eq!(dashboard.tab(), Tab::Settings);
    assert!(dashboard.modal().is_none());

    let page = render(&dashboard, 80, 22);
    assert!(page.contains("F4 Settings"));
    assert!(page.contains("Output format · MP3"));
    assert!(page.contains("Check media tools"));
    assert!(!page.contains("Paste a URL"));
    let compact = render(&dashboard, 30, 10);
    assert!(compact.contains("F4"));
    assert!(compact.contains("Output format · MP3"));

    press(&mut dashboard, KeyCode::Enter);
    assert!(dashboard.modal().is_none());
    assert!(render(&dashboard, 80, 22).contains("M4A"));
    press(&mut dashboard, KeyCode::Down);
    press(&mut dashboard, KeyCode::Enter);
    wait_for_action(&mut dashboard).await;
    assert_eq!(dashboard.tab(), Tab::Settings);
    assert_eq!(load_settings(&app.paths)?.format, "m4a");

    press(&mut dashboard, KeyCode::Down);
    press(&mut dashboard, KeyCode::Down);
    let original = app.settings()?.concurrency;
    press(&mut dashboard, KeyCode::Enter);
    for _ in original.to_string().chars() {
        press(&mut dashboard, KeyCode::Backspace);
    }
    press(&mut dashboard, KeyCode::Char('9'));
    press(&mut dashboard, KeyCode::Enter);
    wait_for_action(&mut dashboard).await;
    assert!(dashboard.message().contains("concurrency"));
    assert!(render(&dashboard, 80, 22).contains("Concurrent downloads (1–8)"));
    press(&mut dashboard, KeyCode::Esc);
    assert_eq!(load_settings(&app.paths)?.concurrency, original);

    press(&mut dashboard, KeyCode::F(1));
    assert_eq!(dashboard.tab(), Tab::Downloads);
    assert_eq!(dashboard.input(), "Saved input");
    dashboard.shutdown().await?;
    app.close().await
}

#[tokio::test]
async fn media_tool_results_stay_in_settings() -> Result<()> {
    let root = tempfile::tempdir()?;
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let (mut dashboard, app) = fixture_with_runner(
        root.path(),
        FixtureRunner {
            gate: Some(gate.clone()),
            started: Some(started.clone()),
        },
    )?;
    press(&mut dashboard, KeyCode::F(4));
    for _ in super::fields(&app.settings()?) {
        press(&mut dashboard, KeyCode::Down);
    }
    press(&mut dashboard, KeyCode::Enter);
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("Tool checks should start");
    press(&mut dashboard, KeyCode::F(1));
    dashboard.handle(Event::Paste("Saved while checking tools".into()));
    assert_eq!(dashboard.input(), "Saved while checking tools");
    assert!(!dashboard.is_busy());
    gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), async {
        while dashboard.settings.checks.is_none() {
            dashboard.pump().await;
        }
    })
    .await
    .expect("Tool checks should finish");
    press(&mut dashboard, KeyCode::F(4));
    assert_eq!(dashboard.tab(), Tab::Settings);
    assert!(dashboard.modal().is_none());
    let page = render(&dashboard, 80, 22);
    for tool in ["ytdlp", "ffmpeg", "ffprobe", "deno"] {
        assert!(page.contains(&format!("✓ {tool} · Fixture tool")));
    }
    press(&mut dashboard, KeyCode::Esc);
    assert!(render(&dashboard, 80, 22).contains("Check media tools"));
    dashboard.shutdown().await?;
    app.close().await
}

#[tokio::test]
async fn tune_follows_a_settings_format_change_until_edited() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (mut dashboard, app) = fixture(root.path())?;
    press(&mut dashboard, KeyCode::F(4));
    press(&mut dashboard, KeyCode::Enter);
    press(&mut dashboard, KeyCode::Down);
    press(&mut dashboard, KeyCode::Enter);
    wait_for_action(&mut dashboard).await;
    assert_eq!(app.settings()?.format, "m4a");
    press(&mut dashboard, KeyCode::F(2));
    assert!(render(&dashboard, 80, 22).contains("Output format  M4A"));
    press(&mut dashboard, KeyCode::Char('s'));
    assert_eq!(load_settings(&app.paths)?.format, "m4a");

    press(&mut dashboard, KeyCode::Down);
    press(&mut dashboard, KeyCode::Right);
    assert!(render(&dashboard, 80, 22).contains("Output format  OPUS"));
    press(&mut dashboard, KeyCode::F(4));
    press(&mut dashboard, KeyCode::Enter);
    press(&mut dashboard, KeyCode::Up);
    press(&mut dashboard, KeyCode::Enter);
    wait_for_action(&mut dashboard).await;
    press(&mut dashboard, KeyCode::F(2));
    assert!(render(&dashboard, 80, 22).contains("Output format  OPUS"));
    assert_eq!(load_settings(&app.paths)?.format, "mp3");
    dashboard.shutdown().await?;
    app.close().await
}

#[tokio::test]
async fn picks_a_six_band_preset_plots_and_saves_it() -> Result<()> {
    use musicdl_core::types::EqBands;
    let root = tempfile::tempdir()?;
    let (mut dashboard, app) = fixture(root.path())?;
    press(&mut dashboard, KeyCode::F(2));
    let wide = render(&dashboard, 100, 24);
    assert!(wide.contains("EQ curve"));
    assert!(wide.contains("15000 Hz") && wide.contains("Six bands"));
    for _ in 0..3 {
        press(&mut dashboard, KeyCode::Down);
    }
    press(&mut dashboard, KeyCode::Enter);
    assert!(render(&dashboard, 65, 24).contains("Acoustic"));
    press(&mut dashboard, KeyCode::Down);
    press(&mut dashboard, KeyCode::Enter);
    assert!(render(&dashboard, 65, 24).contains("EQ preset      Acoustic"));
    press(&mut dashboard, KeyCode::Char('s'));
    assert!(matches!(
        load_settings(&app.paths)?.tuning.unwrap().gains,
        EqBands::Six(_)
    ));
    press(&mut dashboard, KeyCode::Char('r'));
    assert!(render(&dashboard, 65, 24).contains("EQ preset      Flat"));
    dashboard.shutdown().await?;
    app.close().await
}

#[tokio::test]
async fn discord_settings_accept_only_an_optional_public_id() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (mut dashboard, app) = fixture(root.path())?;
    press(&mut dashboard, KeyCode::F(4));
    for _ in 0..super::fields(&app.settings()?)
        .iter()
        .position(|field| *field == super::Field::DiscordApplicationId)
        .unwrap()
    {
        press(&mut dashboard, KeyCode::Down);
    }
    press(&mut dashboard, KeyCode::Enter);
    dashboard.handle(Event::Paste("not-an-id".into()));
    press(&mut dashboard, KeyCode::Enter);
    wait_for_action(&mut dashboard).await;
    assert!(
        dashboard
            .message()
            .contains("public Discord Application ID")
    );
    assert!(app.settings()?.discord_application_id.is_none());
    press(&mut dashboard, KeyCode::Esc);
    press(&mut dashboard, KeyCode::Enter);
    dashboard.handle(Event::Paste("123456789012345678".into()));
    press(&mut dashboard, KeyCode::Enter);
    wait_for_action(&mut dashboard).await;
    assert_eq!(
        load_settings(&app.paths)?.discord_application_id.as_deref(),
        Some("123456789012345678")
    );
    press(&mut dashboard, KeyCode::Up);
    press(&mut dashboard, KeyCode::Enter);
    press(&mut dashboard, KeyCode::Down);
    press(&mut dashboard, KeyCode::Enter);
    wait_for_action(&mut dashboard).await;
    assert!(!load_settings(&app.paths)?.discord_presence);
    dashboard.shutdown().await?;
    app.close().await
}

#[tokio::test]
async fn transition_settings_save_mode_and_show_duration_for_overlaps() -> Result<()> {
    use musicdl_core::settings::TrackTransition;

    let root = tempfile::tempdir()?;
    let (mut dashboard, app) = fixture(root.path())?;
    press(&mut dashboard, KeyCode::F(4));
    let page = render(&dashboard, 80, 26);
    assert!(page.contains("Track transitions · Off"));
    assert!(!page.contains("Crossfade duration"));
    let settings = app.settings()?;
    let row = super::fields(&settings)
        .iter()
        .position(|field| *field == super::Field::TrackTransition)
        .unwrap();
    for _ in 0..row {
        press(&mut dashboard, KeyCode::Down);
    }
    press(&mut dashboard, KeyCode::Enter);
    press(&mut dashboard, KeyCode::Down);
    press(&mut dashboard, KeyCode::Enter);
    wait_for_action(&mut dashboard).await;
    assert_eq!(
        load_settings(&app.paths)?.track_transition,
        TrackTransition::Gapless
    );

    press(&mut dashboard, KeyCode::Enter);
    press(&mut dashboard, KeyCode::Down);
    press(&mut dashboard, KeyCode::Enter);
    wait_for_action(&mut dashboard).await;
    assert!(render(&dashboard, 80, 26).contains("Crossfade duration · 5 sec"));
    press(&mut dashboard, KeyCode::Down);
    press(&mut dashboard, KeyCode::Enter);
    press(&mut dashboard, KeyCode::Backspace);
    dashboard.handle(Event::Paste("13".into()));
    press(&mut dashboard, KeyCode::Enter);
    assert!(dashboard.message().contains("1 to 12"));
    press(&mut dashboard, KeyCode::Esc);
    press(&mut dashboard, KeyCode::Enter);
    press(&mut dashboard, KeyCode::Backspace);
    dashboard.handle(Event::Paste("8".into()));
    press(&mut dashboard, KeyCode::Enter);
    wait_for_action(&mut dashboard).await;
    let settings = load_settings(&app.paths)?;
    assert_eq!(settings.track_transition, TrackTransition::Crossfade);
    assert_eq!(settings.crossfade_seconds, 8);
    assert!(render(&dashboard, 80, 26).contains("Crossfade duration · 8 sec"));

    press(&mut dashboard, KeyCode::Up);
    press(&mut dashboard, KeyCode::Enter);
    press(&mut dashboard, KeyCode::Down);
    press(&mut dashboard, KeyCode::Enter);
    wait_for_action(&mut dashboard).await;
    let settings = load_settings(&app.paths)?;
    assert_eq!(settings.track_transition, TrackTransition::Smart);
    assert_eq!(settings.crossfade_seconds, 8);
    let view = render(&dashboard, 80, 26);
    assert!(view.contains("Track transitions · Smart"));
    assert!(view.contains("Crossfade duration · 8 sec"));
    dashboard.shutdown().await?;
    app.close().await
}
