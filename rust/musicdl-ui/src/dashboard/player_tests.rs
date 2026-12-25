use super::*;
use crossterm::event::KeyEvent;
use musicdl_core::{
    settings::{AppPaths, defaults},
    store::Store,
};
use musicdl_media::{lyrics::TimedLine, process::ProcessRunner};
use ratatui::{Terminal, backend::TestBackend, buffer::Buffer, style::Modifier};

fn player_fixture(root: &Path) -> Result<Dashboard> {
    let paths = AppPaths {
        config: root.into(),
        state: root.into(),
        settings: root.join("config.json"),
        database: root.join("musicdl.sqlite"),
        staging: root.join("staging"),
        lock: root.join("worker.lock"),
    };
    let store = Store::open(&paths.database)?;
    let app = MusicDL::new(defaults(root), paths, store, Arc::new(ProcessRunner));
    let mut dashboard = Dashboard::new(app, Tab::Player)?;
    let tracks: Arc<[LibraryTrack]> = (1..=16)
        .map(|number| LibraryTrack {
            id: number.to_string(),
            path: root
                .join(format!("{number}.wav"))
                .to_string_lossy()
                .into_owned(),
            title: format!("Fixture track {number:02}"),
            artist: "Fixture artist".into(),
            album: "Fixture album".into(),
            duration: 150.0,
            ..LibraryTrack::default()
        })
        .collect();
    dashboard.player.play_tracks(tracks.clone(), 0)?;
    dashboard.lyrics_track = Some(tracks[0].path.clone());
    dashboard.lyrics = Some(PlaybackLyrics::Synced(vec![
        TimedLine {
            millis: 0,
            text: "Active lyric".into(),
        },
        TimedLine {
            millis: 2_000,
            text: "Following lyric".into(),
        },
    ]));
    dashboard.library = Some(LibrarySnapshot {
        query: dashboard.library_query(),
        revision: (0, 0),
        tracks,
        playlists: Vec::new(),
    });
    dashboard.track_row = 1;
    Ok(dashboard)
}

fn press(dashboard: &mut Dashboard, code: KeyCode) {
    assert!(!dashboard.handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE))));
}

fn screen(dashboard: &Dashboard, width: u16, height: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| dashboard.render(frame)).unwrap();
    terminal.backend().buffer().clone()
}

fn lines(screen: &Buffer, from: u16) -> Vec<String> {
    (0..screen.area.height)
        .map(|y| {
            (from..screen.area.width)
                .map(|x| screen.cell((x, y)).unwrap().symbol())
                .collect::<String>()
        })
        .collect()
}

#[tokio::test]
async fn split_player_keeps_transport_and_current_lyrics_visible() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut dashboard = player_fixture(root.path())?;
    let buffer = screen(&dashboard, 120, 32);
    let page = lines(&buffer, 0);
    let right = lines(&buffer, 42);
    assert!(page.iter().any(|line| line.contains("▶ Fixture track 01")));
    assert!(
        page.iter()
            .any(|line| line.contains("›   Fixture track 02"))
    );
    assert!(right.iter().any(|line| line.contains("Fixture album")));
    let lyric_row = right
        .iter()
        .position(|line| line.contains("Active lyric"))
        .unwrap();
    let active_x = (42..buffer.area.width)
        .find(|&x| buffer.cell((x, lyric_row as u16)).unwrap().symbol() == "A")
        .unwrap();
    assert!(
        buffer
            .cell((active_x, lyric_row as u16))
            .unwrap()
            .modifier
            .contains(Modifier::BOLD)
    );
    assert!(right.iter().any(|line| line.contains("Following lyric")));
    assert!(
        page[26..]
            .iter()
            .any(|line| line.contains("Space Pause") && line.contains("Vol 75%"))
    );
    assert!(!right.iter().any(|line| line.contains("Fixture track 03")));

    dashboard.lyrics_track = Some("different track".into());
    let updated = lines(&screen(&dashboard, 120, 32), 42).join("\n");
    assert!(updated.contains("Looking up lyrics…"));
    assert!(!updated.contains("Active lyric"));

    for (width, height) in [(60, 32), (38, 16), (26, 9)] {
        let view = lines(&screen(&dashboard, width, height), 0);
        assert!(
            view.iter().any(|line| line.contains("Space Pause")),
            "{width}×{height}"
        );
        assert!(
            view.iter().any(|line| line.contains("Vol 75%")),
            "{width}×{height}"
        );
    }
    dashboard.shutdown().await
}

#[tokio::test]
async fn queue_can_be_browsed_and_collapsed_without_changing_playback() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut dashboard = player_fixture(root.path())?;
    let current = dashboard.player.track().unwrap().id.clone();
    let default = lines(&screen(&dashboard, 120, 32), 42).join("\n");
    assert!(default.contains("Up next · Fixture track 02"));
    assert!(!default.contains("Fixture track 03"));

    press(&mut dashboard, KeyCode::Char('u'));
    assert_eq!(dashboard.player_focus, PlayerFocus::Queue);
    let expanded = lines(&screen(&dashboard, 120, 32), 42).join("\n");
    assert!(expanded.contains("Up next · 15"));
    assert!(expanded.contains("Fixture track 03"));
    assert!(!expanded.contains("Fixture track 16"));
    assert!(expanded.contains("Active lyric"));
    for _ in 0..20 {
        press(&mut dashboard, KeyCode::Down);
    }
    assert!(
        lines(&screen(&dashboard, 120, 32), 42)
            .join("\n")
            .contains("Fixture track 16")
    );
    assert!(
        lines(&screen(&dashboard, 42, 15), 0)
            .join("\n")
            .contains("Fixture track 16")
    );

    press(&mut dashboard, KeyCode::Enter);
    assert_eq!(dashboard.player.track().unwrap().id, current);
    press(&mut dashboard, KeyCode::Esc);
    assert_eq!(dashboard.player_focus, PlayerFocus::Tracks);
    assert!(!dashboard.player_queue_expanded);
    assert!(
        !lines(&screen(&dashboard, 120, 32), 42)
            .join("\n")
            .contains("Fixture track 03")
    );
    dashboard.shutdown().await
}

#[tokio::test]
async fn expanded_queue_shows_the_selection_at_nine_rows_with_notices() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut dashboard = player_fixture(root.path())?;
    dashboard.message = "Library scan finished".into();
    press(&mut dashboard, KeyCode::Char('u'));
    for _ in 0..14 {
        press(&mut dashboard, KeyCode::Down);
    }

    for second_notice in [false, true] {
        dashboard.update = second_notice.then(|| "2.0.0".into());
        for width in [24, 42, 60, 80, 120] {
            let view = lines(&screen(&dashboard, width, 9), 0).join("\n");
            assert!(view.contains("Library scan finished"), "{width}×9");
            assert!(view.contains("Space Pause"), "{width}×9");
            assert!(
                view.contains("› Fixture track 16"),
                "Selected queue entry is hidden at {width}×9 with second notice {second_notice}:\n{view}"
            );
        }
    }
    dashboard.shutdown().await
}

#[tokio::test]
async fn expanding_the_queue_keeps_the_lyric_visible_at_nineteen_and_twenty_rows() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut dashboard = player_fixture(root.path())?;
    for height in [19, 20] {
        let collapsed = lines(&screen(&dashboard, 60, height), 0).join("\n");
        assert!(collapsed.contains("Active lyric"), "60×{height}");
        press(&mut dashboard, KeyCode::Char('u'));
        let expanded = lines(&screen(&dashboard, 60, height), 0).join("\n");
        assert!(expanded.contains("› Fixture track 02"), "60×{height}");
        assert!(
            expanded.contains("Active lyric"),
            "Expanding the queue hid the active lyric at 60×{height}:\n{expanded}"
        );
        press(&mut dashboard, KeyCode::Char('u'));
    }
    dashboard.shutdown().await
}
