use crate::{
    dashboard::{Dashboard, Tab},
    downloads::{DownloadFocus, active_jobs, queued_jobs, recent_rate},
    modal::{Modal, PromptKind},
    player::{Audition, PlayerFocus},
    settings::fields,
    tune::{LAYOUT_ROW, preset_name},
};
use musicdl_core::{
    safety::{clean_text, redact},
    store::now_ms,
    types::{EqBands, Job, LibraryTrack},
};
use musicdl_media::{
    lyrics::{PlaybackLyrics, current_line},
    spotify::metadata_status,
};
use musicdl_playback::{PlaybackSnapshot, PlaybackStatus};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    symbols::Marker,
    text::{Line, Span},
    widgets::{
        Axis, Block, BorderType, Borders, Chart, Clear, Dataset, GraphType, LineGauge, List,
        ListItem, ListState, Paragraph, Sparkline, Wrap,
    },
};
use tui_input::Input;

fn colors(theme: &str) -> (Color, Color, Color) {
    match theme {
        "amber" => (
            Color::Rgb(247, 191, 98),
            Color::Rgb(177, 163, 147),
            Color::Rgb(101, 84, 62),
        ),
        "mono" => (Color::White, Color::Gray, Color::DarkGray),
        _ => (
            Color::Rgb(114, 228, 196),
            Color::Rgb(135, 149, 173),
            Color::Rgb(58, 73, 92),
        ),
    }
}
pub(crate) fn time(seconds: Option<f64>) -> String {
    let Some(seconds) = seconds.filter(|s| s.is_finite()) else {
        return "—".into();
    };
    let rounded = (seconds + 0.5).floor().max(0.0) as u64;
    format!("{}:{:02}", rounded / 60, rounded % 60)
}
pub(crate) fn input(frame: &mut Frame<'_>, area: Rect, value: &Input, focused: bool) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let scroll = value.visual_scroll(area.width.saturating_sub(1) as usize);
    frame.render_widget(
        Paragraph::new(clean_text(value.value())).scroll((0, scroll.min(u16::MAX as usize) as u16)),
        area,
    );
    if focused {
        let x = area.x.saturating_add(
            value
                .visual_cursor()
                .saturating_sub(scroll)
                .min(area.width.saturating_sub(1) as usize) as u16,
        );
        frame.set_cursor_position((x, area.y));
    }
}

pub(crate) fn modal(frame: &mut Frame<'_>, area: Rect, modal: &Modal, accent: Color) {
    let [title, body, help] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(1),
        Constraint::Length(2),
    ])
    .areas(area);
    prompt_fields(frame, title, body, modal, accent);
    let prefix = if modal.kind == PromptKind::Multiselect {
        format!(
            "{} selected · Space toggle · a all · ",
            modal.selected.len()
        )
    } else {
        String::new()
    };
    frame.render_widget(
        Paragraph::new(format!("{prefix}↑ ↓ choose · Enter confirm · Esc cancel"))
            .style(Style::default().fg(Color::DarkGray))
            .wrap(Wrap { trim: false }),
        help,
    );
}

fn prompt_fields(frame: &mut Frame<'_>, title: Rect, body: Rect, modal: &Modal, accent: Color) {
    frame.render_widget(
        Paragraph::new(clean_text(&modal.message))
            .style(Style::default().add_modifier(Modifier::BOLD))
            .wrap(Wrap { trim: false }),
        title,
    );
    if modal.kind == PromptKind::Text {
        input(frame, body, &modal.input, true);
    } else {
        let rows = body.height.max(1) as usize;
        let start = modal.cursor.saturating_sub(rows - 1);
        let items = modal
            .options
            .iter()
            .enumerate()
            .skip(start)
            .take(rows)
            .map(|(index, option)| {
                let focus = index == modal.cursor;
                let mark = if modal.kind == PromptKind::Multiselect {
                    if modal.selected.contains(&option.value) {
                        "◉ "
                    } else {
                        "○ "
                    }
                } else {
                    ""
                };
                let hint = option
                    .hint
                    .as_ref()
                    .map(|h| format!(" ({})", clean_text(h)))
                    .unwrap_or_default();
                ListItem::new(format!(
                    "{}{}{}{hint}",
                    if focus { "› " } else { "  " },
                    mark,
                    clean_text(&option.label)
                ))
                .style(if focus {
                    Style::default().fg(accent)
                } else {
                    Style::default()
                })
            })
            .collect::<Vec<_>>();
        frame.render_widget(List::new(items), body);
    }
}

pub(crate) fn dashboard(frame: &mut Frame<'_>, state: &Dashboard) {
    let region = frame.area();
    if region.width < 24 || region.height < 9 {
        frame.render_widget(Paragraph::new("MusicDL · Resize terminal"), region);
        return;
    }
    let area = region.inner(Margin {
        horizontal: u16::from(region.width >= 60),
        vertical: 0,
    });
    let theme = Theme::new(&state.snapshot.settings.theme);
    let mut notices = Vec::new();
    if let Some(metadata) = &state.metadata {
        notices.push(Line::styled(
            format!("◐ {} · Esc cancels", clean_text(&metadata_status(metadata))),
            Style::default().fg(theme.accent),
        ));
    }
    if let Some(version) = &state.update {
        let text = if region.width >= 48 {
            format!("MusicDL {version} available · Run musicdl update")
        } else {
            "Update · musicdl update".into()
        };
        notices.push(Line::styled(text, Style::default().fg(theme.accent)));
    }
    notices.extend(
        state
            .message
            .lines()
            .take(if region.height >= 24 { 3 } else { 1 })
            .map(|line| Line::styled(clean_text(line), Style::default().fg(theme.muted))),
    );
    let snapshot = state.player.snapshot();
    let mini = if state.tab != Tab::Player {
        state.player.track_at(&snapshot)
    } else {
        None
    };
    notices.truncate(usize::from(
        area.height.saturating_sub(7 + u16::from(mini.is_some())),
    ));
    let [title, nav, content, notices_area, mini_area, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(notices.len() as u16),
        Constraint::Length(u16::from(mini.is_some())),
        Constraint::Length(2),
    ])
    .areas(area);

    frame.render_widget(
        Line::from(vec![
            Span::styled("MusicDL", theme.emphasis()),
            Span::raw("  "),
            Span::styled(
                if state.tab == Tab::Downloads {
                    format!(
                        "{} output · {} workers",
                        state.snapshot.settings.format.to_uppercase(),
                        state.snapshot.settings.concurrency
                    )
                } else {
                    state.tab.name().into()
                },
                Style::default().fg(theme.muted),
            ),
        ]),
        title,
    );
    let tabs = Tab::ALL
        .iter()
        .enumerate()
        .map(|(index, tab)| {
            let label = if region.width >= 48 {
                format!(" F{} {} ", index + 1, tab.name())
            } else if region.width >= 35 {
                format!(" {} ", tab.name())
            } else {
                format!(" F{} ", index + 1)
            };
            Span::styled(
                label,
                if *tab == state.tab {
                    Style::default()
                        .fg(Color::Black)
                        .bg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.muted)
                },
            )
        })
        .collect::<Vec<_>>();
    frame.render_widget(Line::from(tabs), nav);

    match state.tab {
        Tab::Downloads => downloads(frame, content, state, theme),
        Tab::Tune => tune(frame, content, state, theme),
        Tab::Player => player(frame, content, state, &snapshot, theme),
        Tab::Settings => settings(frame, content, state, theme),
    }
    frame.render_widget(Paragraph::new(notices), notices_area);
    if let Some(track) = mini {
        frame.render_widget(
            Line::styled(
                format!(
                    "{} · {} — {}  {}",
                    playback_label(state.player.status_at(&snapshot)),
                    clean_text(&track.title),
                    clean_text(&track.artist),
                    time(Some(state.player.position_at(&snapshot))),
                ),
                Style::default().fg(theme.accent),
            ),
            mini_area,
        );
    }
    let help = match state.tab {
        Tab::Downloads => match state.downloads.focus {
            DownloadFocus::Input => "Enter preview · Tab jobs · F4 settings",
            DownloadFocus::Active => "↑ ↓ select · c cancel · Tab queue · Esc input",
            DownloadFocus::Queue => "↑ ↓ select · c cancel · r retry · Enter details",
            DownloadFocus::Recent => "↑ ↓ select · Enter details · Esc input",
        },
        Tab::Tune => {
            if state.tune.preset_picker.is_some() {
                "↑ ↓ choose preset · Enter apply · Esc cancel"
            } else if state.tune.export.is_some() {
                "x cancel export · o original · p tuned preview"
            } else if state.tune.field == LAYOUT_ROW {
                "Enter switch layout and reset gains · s save for downloads"
            } else {
                "↑ ↓ field · ← → adjust · Enter pick · r reset EQ · s save · o original · p tuned · a player EQ · e export"
            }
        }
        Tab::Player if state.filtering => "Type to filter · Enter done · Esc close search",
        Tab::Player => match state.player_focus {
            PlayerFocus::Tracks => {
                "Enter play · / search · u queue · i import · d details · t tune · Tab playlists"
            }
            PlayerFocus::Playlists => "Enter browse · m manage playlists · u queue · Tab controls",
            PlayerFocus::Transport => "← → seek · -/+ volume · s stop · PgUp/PgDn lyrics · u queue",
            PlayerFocus::Queue => "↑ ↓ browse queue · u or Esc collapse · Tab library",
        },
        Tab::Settings if state.settings.editor.is_some() => {
            if state.busy {
                "Saving settings…"
            } else if state
                .settings
                .editor
                .as_ref()
                .is_some_and(|editor| editor.kind == PromptKind::Text)
            {
                "Enter save · Esc cancel"
            } else {
                "↑ ↓ choose · Enter save · Esc cancel"
            }
        }
        Tab::Settings if state.settings.checks.is_some() => "↑ ↓ select · Esc back",
        Tab::Settings if state.settings.checking => "",
        Tab::Settings => "↑ ↓ select · Enter edit or run",
    };
    frame.render_widget(
        Paragraph::new(help)
            .style(Style::default().fg(theme.muted))
            .wrap(Wrap { trim: true }),
        footer,
    );
    if let Some(request) = &state.modal {
        let popup = if content.height >= 8 { content } else { area }.inner(Margin {
            horizontal: u16::from(area.width >= 60) * 3,
            vertical: 0,
        });
        frame.render_widget(Clear, popup);
        let inner = panel(frame, popup, "MusicDL", theme, true);
        modal(frame, inner, &request.modal, theme.accent);
    }
}

fn settings(frame: &mut Frame<'_>, area: Rect, state: &Dashboard, theme: Theme) {
    let page = &state.settings;
    let area = panel(frame, area, " Settings ", theme, true);
    if let Some(editor) = &page.editor {
        let [title, body] = Layout::vertical([
            Constraint::Length(if area.height >= 5 { 2 } else { 1 }),
            Constraint::Min(1),
        ])
        .areas(area);
        prompt_fields(frame, title, body, editor, theme.accent);
    } else if page.checking {
        frame.render_widget(
            Paragraph::new("Checking media tools…").style(theme.emphasis()),
            area,
        );
    } else if let Some(checks) = &page.checks {
        browse_rows(
            frame,
            area,
            checks.iter().map(|check| {
                let status = if check.ok { "✓" } else { "✗" };
                format!("{status} {} · {}", check.name, redact(&check.detail))
            }),
            Some(page.check_row),
            theme,
            "No tool check results",
        );
    } else {
        let rows = fields(&state.snapshot.settings)
            .iter()
            .map(|field| {
                format!(
                    "{} · {}",
                    field.label(),
                    field.value(&state.snapshot.settings)
                )
            })
            .chain(std::iter::once("Check media tools".into()));
        browse_rows(frame, area, rows, Some(page.row), theme, "");
    }
}

#[derive(Clone, Copy)]
struct Theme {
    accent: Color,
    muted: Color,
    border: Color,
}

impl Theme {
    fn new(name: &str) -> Self {
        let (accent, muted, border) = colors(name);
        Self {
            accent,
            muted,
            border,
        }
    }

    fn emphasis(self) -> Style {
        Style::default()
            .fg(self.accent)
            .add_modifier(Modifier::BOLD)
    }
}

fn panel(
    frame: &mut Frame<'_>,
    area: Rect,
    title: impl Into<Line<'static>>,
    theme: Theme,
    focused: bool,
) -> Rect {
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if focused { theme.accent } else { theme.border }));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

fn browse_rows(
    frame: &mut Frame<'_>,
    area: Rect,
    rows: impl IntoIterator<Item = String>,
    selected: Option<usize>,
    theme: Theme,
    empty: &str,
) {
    let height = usize::from(area.height);
    if height == 0 {
        return;
    }
    let start = selected.unwrap_or(0).saturating_sub(height - 1);
    let items = rows
        .into_iter()
        .skip(start)
        .take(height)
        .map(|row| ListItem::new(clean_text(&row)))
        .collect::<Vec<_>>();
    if items.is_empty() {
        frame.render_widget(
            Paragraph::new(empty).style(Style::default().fg(theme.muted)),
            area,
        );
        return;
    }
    let mut state = ListState::default().with_selected(selected.map(|row| row - start));
    frame.render_stateful_widget(
        List::new(items)
            .highlight_style(theme.emphasis())
            .highlight_symbol("› "),
        area,
        &mut state,
    );
}

fn downloads(frame: &mut Frame<'_>, area: Rect, state: &Dashboard, theme: Theme) {
    let focused = state.downloads.focus;
    let stats_height = if area.height >= 15 { 4 } else { 2 };
    let [search, rates, lists] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(stats_height),
        Constraint::Min(2),
    ])
    .areas(area);
    let search = panel(
        frame,
        search,
        " Paste a URL or search for music... ",
        theme,
        focused == DownloadFocus::Input,
    );
    input(
        frame,
        search,
        &state.downloads.input,
        focused == DownloadFocus::Input && !state.busy && state.modal.is_none(),
    );

    let active = active_jobs(&state.snapshot.jobs).collect::<Vec<_>>();
    let queued = queued_jobs(&state.snapshot.jobs).collect::<Vec<_>>();
    let latest = state
        .downloads
        .speed
        .back()
        .copied()
        .flatten()
        .map(|value| speed_text(value as f64))
        .unwrap_or_else(|| "—".into());
    if rates.height > 2 {
        let graph = panel(
            frame,
            rates,
            format!(" Download speed · 60 s · {latest} "),
            theme,
            false,
        );
        let columns = usize::from(graph.width).min(60);
        let len = columns.min(state.downloads.speed.len());
        if state.downloads.speed.iter().any(Option::is_some) {
            let samples = std::iter::repeat_n(None, columns - len).chain(
                state
                    .downloads
                    .speed
                    .iter()
                    .skip(state.downloads.speed.len() - len)
                    .copied(),
            );
            frame.render_widget(
                Sparkline::default()
                    .data(samples)
                    .absent_value_symbol(" ")
                    .style(Style::default().fg(theme.accent)),
                graph,
            );
        } else {
            let label = if active.is_empty() {
                "No active transfers"
            } else {
                "Waiting for transfer data"
            };
            frame.render_widget(
                Paragraph::new(label).style(Style::default().fg(theme.muted)),
                graph,
            );
        }
    } else {
        frame.render_widget(
            Paragraph::new(format!(
                "{latest} · {} active · {} in queue · {} recent",
                active.len(),
                queued.len(),
                state.snapshot.history.len()
            ))
            .style(Style::default().fg(theme.muted)),
            rates,
        );
    }

    let (active_area, queue_area, recent_area) = if lists.width >= 76 {
        let [jobs, recent] =
            Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)])
                .areas(lists);
        let [active_area, queue_area] = Layout::vertical([
            Constraint::Length((active.len() as u16 + 2).clamp(3, 6)),
            Constraint::Min(3),
        ])
        .areas(jobs);
        (active_area, queue_area, recent)
    } else if lists.height >= 9 {
        let [active_area, queue_area, recent_area] =
            Layout::vertical([Constraint::Fill(1); 3]).areas(lists);
        (active_area, queue_area, recent_area)
    } else {
        match focused {
            DownloadFocus::Input | DownloadFocus::Active => (lists, Rect::ZERO, Rect::ZERO),
            DownloadFocus::Queue => (Rect::ZERO, lists, Rect::ZERO),
            DownloadFocus::Recent => (Rect::ZERO, Rect::ZERO, lists),
        }
    };
    let now = now_ms();
    if !active_area.is_empty() {
        let area = panel(
            frame,
            active_area,
            format!(" Active · {} ", active.len()),
            theme,
            focused == DownloadFocus::Active,
        );
        browse_rows(
            frame,
            area,
            active.iter().map(|job| active_label(job, now)),
            (focused == DownloadFocus::Active).then_some(state.downloads.active_row),
            theme,
            "No active jobs",
        );
    }
    if !queue_area.is_empty() {
        let area = panel(
            frame,
            queue_area,
            format!(" Queue · {} ", queued.len()),
            theme,
            focused == DownloadFocus::Queue,
        );
        browse_rows(
            frame,
            area,
            queued.iter().map(|job| {
                format!(
                    "{} · {}{}",
                    job.status,
                    job.track.title,
                    job.error
                        .as_deref()
                        .map(|error| format!(" · {}", redact(error)))
                        .unwrap_or_default()
                )
            }),
            (focused == DownloadFocus::Queue).then_some(state.downloads.queue_row),
            theme,
            "Queue empty",
        );
    }
    if !recent_area.is_empty() {
        let area = panel(
            frame,
            recent_area,
            " Recent activity ",
            theme,
            focused == DownloadFocus::Recent,
        );
        browse_rows(
            frame,
            area,
            state
                .snapshot
                .history
                .iter()
                .map(|entry| format!("{} · {}", entry.status, entry.title)),
            (focused == DownloadFocus::Recent).then_some(state.downloads.recent_row),
            theme,
            "No download history",
        );
    }
}

fn active_label(job: &Job, now: i64) -> String {
    let Some(progress) = &job.progress else {
        return format!("{} · {}", job.status, job.track.title);
    };
    let mut fields = Vec::new();
    if let Some(percent) = progress.percent.filter(|value| value.is_finite()) {
        fields.push(format!("{:.0}%", percent.clamp(0.0, 100.0)));
    }
    if let Some(rate) = recent_rate(job, now) {
        fields.push(speed_text(rate));
        if let Some(eta) = progress
            .eta
            .filter(|value| value.is_finite() && *value >= 0.0)
        {
            fields.push(format!("ETA {}", time(Some(eta))));
        }
    }
    if fields.is_empty() {
        fields.push(progress.stage.clone());
    }
    fields.push(job.track.title.clone());
    fields.join(" · ")
}

fn speed_text(bytes: f64) -> String {
    if bytes >= 1_000_000.0 {
        format!("{:.1} MB/s", bytes / 1_000_000.0)
    } else if bytes >= 1_000.0 {
        format!("{:.0} kB/s", bytes / 1_000.0)
    } else {
        format!("{bytes:.0} B/s")
    }
}

fn tune(frame: &mut Frame<'_>, area: Rect, state: &Dashboard, theme: Theme) {
    let tune = &state.tune;
    if let Some(picker) = &tune.preset_picker {
        let area = panel(frame, area, " Tune audio ", theme, true);
        let [title, body] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
        prompt_fields(frame, title, body, picker, theme.accent);
        return;
    }
    let [form, info] = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(if area.height >= 13 { 3 } else { 1 }),
    ])
    .areas(area);
    let bands = tune.options.equalizer.gains;
    let form = if form.width >= 76 && form.height >= 10 {
        let [controls, graph] =
            Layout::horizontal([Constraint::Percentage(53), Constraint::Percentage(47)])
                .areas(form);
        eq_graph(frame, graph, bands, theme);
        controls
    } else {
        form
    };
    let form = panel(frame, form, " Tune audio ", theme, true);
    let track = tune.track.as_ref().map_or_else(
        || "Enter to choose a track".into(),
        |track| format!("{} — {}", track.title, track.artist),
    );
    let bitrate = if matches!(tune.options.format.as_str(), "flac" | "original") {
        "—".into()
    } else {
        tune.options
            .bitrate_kbps
            .map_or_else(|| "Auto".into(), |rate| format!("{rate} kb/s"))
    };
    let mut rows = vec![
        format!("Track          {track}"),
        format!("Output format  {}", tune.options.format.to_uppercase()),
        format!("Bitrate target {bitrate}"),
        format!("EQ preset      {}", preset_name(tune.options.equalizer)),
        format!(
            "EQ layout      {}",
            match bands {
                EqBands::Legacy(_) => "Five bands (legacy)",
                EqBands::Six(_) => "Six bands",
            }
        ),
    ];
    rows.extend(
        bands
            .frequencies()
            .iter()
            .zip(bands.gains())
            .map(|(&frequency, &gain)| {
                let label = format!("{} Hz", frequency);
                let marker = ((i16::from(gain) + 12) / 2) as usize;
                let slider = (0..=12)
                    .map(|index| if index == marker { '●' } else { '─' })
                    .collect::<String>();
                format!("{label:<13} {slider}  {gain:+} dB")
            }),
    );
    browse_rows(frame, form, rows, Some(tune.field), theme, "");
    let source = tune.track.as_ref().map_or_else(
        || "Use an indexed track or press t on a track in Player.".into(),
        |track| {
            format!(
                "Source · {} · {:.0} kb/s · {}",
                track.codec.to_uppercase(),
                track.bitrate,
                time(Some(track.duration))
            )
        },
    );
    let audition = state.player.snapshot();
    let notes = if tune.export.is_some() {
        "Exporting a tuned copy…".into()
    } else if tune.preview_task.is_some() {
        "Preparing tuned preview…".into()
    } else if let Some(variant) = state.player.audition {
        let label = if variant == Audition::Original {
            "Original"
        } else {
            "Tuned"
        };
        audition.error.map_or_else(
            || format!("{label} preview · {}", playback_label(audition.status)),
            |error| redact(&error),
        )
    } else if let Some(result) = &tune.result {
        format!(
            "Exported · {} · {:.0} kb/s",
            result.codec.to_uppercase(),
            result.bitrate
        )
    } else if tune.options.format == "original" && !bands.is_flat() {
        "Choose an encoded format to export EQ.".into()
    } else {
        String::new()
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(clean_text(&source)),
            Line::from(clean_text(&notes)),
        ])
        .style(Style::default().fg(theme.muted)),
        info,
    );
}

fn eq_graph(frame: &mut Frame<'_>, area: Rect, bands: EqBands, theme: Theme) {
    let points: Vec<_> = bands
        .gains()
        .iter()
        .enumerate()
        .map(|(index, &gain)| (index as f64, f64::from(gain)))
        .collect();
    let labels: Vec<_> = bands
        .frequencies()
        .iter()
        .map(|&hz| {
            if hz >= 1_000 {
                format!("{}k", f32::from(hz) / 1_000.0)
            } else {
                hz.to_string()
            }
        })
        .collect();
    let area = panel(frame, area, " EQ curve ", theme, false);
    let bounds = [0.0, (points.len() - 1) as f64];
    let zero = [(bounds[0], 0.0), (bounds[1], 0.0)];
    frame.render_widget(
        Chart::new(vec![
            Dataset::default()
                .data(&zero)
                .graph_type(GraphType::Line)
                .marker(Marker::Braille)
                .style(Style::default().fg(theme.border)),
            Dataset::default()
                .data(&points)
                .graph_type(GraphType::Line)
                .marker(Marker::Braille)
                .style(theme.emphasis()),
        ])
        .x_axis(Axis::default().bounds(bounds).labels(labels))
        .y_axis(
            Axis::default()
                .bounds([-12.0, 12.0])
                .labels(["-12", "0", "+12"]),
        ),
        area,
    );
}

fn player(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &Dashboard,
    snapshot: &PlaybackSnapshot,
    theme: Theme,
) {
    let [main, transport] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(if area.height >= 7 { 3 } else { 2 }),
    ])
    .areas(area);
    let track = state.player.track_at(snapshot);
    let playing = track.map(|track| track.id.as_str());
    if main.width >= 78 {
        let [browser, now] =
            Layout::horizontal([Constraint::Percentage(34), Constraint::Percentage(66)])
                .areas(main);
        library_browser(frame, browser, state, playing, theme);
        now_playing(frame, now, state, snapshot, theme);
    } else if main.height < 7 {
        match state.player_focus {
            PlayerFocus::Tracks | PlayerFocus::Playlists => {
                library_browser(frame, main, state, playing, theme);
            }
            PlayerFocus::Transport | PlayerFocus::Queue => {
                now_playing(frame, main, state, snapshot, theme);
            }
        }
    } else {
        let rows = if state.player_focus == PlayerFocus::Queue {
            main.height - 3
        } else {
            ((u32::from(main.height) * 3 / 5) as u16).max(3)
        };
        let [now, browser] =
            Layout::vertical([Constraint::Length(rows), Constraint::Min(2)]).areas(main);
        now_playing(frame, now, state, snapshot, theme);
        library_browser(frame, browser, state, playing, theme);
    }
    player_transport(frame, transport, state, snapshot, theme);
}

fn library_browser(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &Dashboard,
    playing: Option<&str>,
    theme: Theme,
) {
    let enough_space = area.height >= 11;
    let [search, main] = Layout::vertical([
        Constraint::Length(if enough_space { 3 } else { 1 }),
        Constraint::Min(2),
    ])
    .areas(area);
    let search = if enough_space {
        panel(frame, search, " Search library / ", theme, state.filtering)
    } else {
        search
    };
    if state.filter.value().is_empty() && !state.filtering {
        frame.render_widget(
            Paragraph::new("/ Search titles, artists, or albums")
                .style(Style::default().fg(theme.muted)),
            search,
        );
    } else {
        input(
            frame,
            search,
            &state.filter,
            state.filtering && state.modal.is_none(),
        );
    }
    let (tracks, playlists) = if enough_space {
        let [tracks, playlists] =
            Layout::vertical([Constraint::Min(3), Constraint::Length(5)]).areas(main);
        (tracks, playlists)
    } else if state.player_focus == PlayerFocus::Playlists {
        (Rect::ZERO, main)
    } else {
        (main, Rect::ZERO)
    };
    if !tracks.is_empty() {
        let source = state
            .playlist
            .as_deref()
            .and_then(|id| {
                state
                    .library_playlists()
                    .iter()
                    .find(|(playlist, _)| playlist.id == id)
            })
            .map_or("Library", |(playlist, _)| playlist.name.as_str());
        let inner = panel(
            frame,
            tracks,
            format!(" {} ", clean_text(source)),
            theme,
            state.player_focus == PlayerFocus::Tracks,
        );
        browse_rows(
            frame,
            inner,
            state.library_tracks().iter().map(|track| {
                let marker = if playing == Some(track.id.as_str()) {
                    "▶ "
                } else {
                    "  "
                };
                format!("{marker}{} — {}", track.title, track.artist)
            }),
            (state.player_focus == PlayerFocus::Tracks).then_some(state.track_row),
            theme,
            if !state.library_ready() {
                "Updating library…"
            } else if state.filter.value().is_empty() {
                "No available tracks here. Press i to import."
            } else {
                "No matching tracks"
            },
        );
    }
    if !playlists.is_empty() {
        let inner = panel(
            frame,
            playlists,
            " Playlists ",
            theme,
            state.player_focus == PlayerFocus::Playlists,
        );
        browse_rows(
            frame,
            inner,
            std::iter::once("All tracks".into()).chain(
                state
                    .library_playlists()
                    .iter()
                    .map(|(playlist, count)| format!("{} · {count} tracks", playlist.name)),
            ),
            (state.player_focus == PlayerFocus::Playlists).then_some(state.playlist_row),
            theme,
            "",
        );
    }
}

fn now_playing(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &Dashboard,
    snapshot: &PlaybackSnapshot,
    theme: Theme,
) {
    let area = if area.height >= 5 {
        panel(
            frame,
            area,
            " Now playing ",
            theme,
            state.player_focus == PlayerFocus::Queue,
        )
    } else {
        area
    };
    let track = state.player.track_at(snapshot);
    let next = state.player.upcoming_at(snapshot);
    let queue_rows = if state.player_queue_expanded {
        let track_rows = if track.is_some() {
            // Leave room for the title and current lyric, plus credits when space allows.
            area.height.saturating_sub(2).clamp(2, 3)
        } else {
            1
        };
        let budget = area.height.saturating_sub(track_rows).max(1);
        let limit = if state.player_focus == PlayerFocus::Queue && area.height < 9 {
            budget
        } else {
            area.height.div_ceil(3).clamp(2, 9).min(budget)
        };
        limit
            .min(u16::try_from(next.len().saturating_add(1).max(2)).unwrap_or(u16::MAX))
            .min(area.height)
    } else {
        u16::from(!next.is_empty() && area.height >= 2)
    };
    let [track_area, queue] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(queue_rows)]).areas(area);
    if let Some(track) = track {
        let remaining = track_area.height;
        let header_rows = if track_area.width >= 34 && remaining >= 8 {
            (remaining / 3).clamp(4, 8)
        } else if state.player_queue_expanded && remaining >= 2 {
            (remaining - 1).min(3)
        } else {
            remaining.min(3)
        };
        let [header, lyrics] =
            Layout::vertical([Constraint::Length(header_rows), Constraint::Min(0)])
                .areas(track_area);
        player_track_header(frame, header, state, track, theme);
        render_lyrics(
            frame,
            lyrics,
            state,
            theme,
            state.player.position_at(snapshot),
            state.lyrics_track.as_deref() == Some(track.path.as_str()),
        );
    } else {
        frame.render_widget(
            Line::styled("Choose a track and press Enter.", theme.muted),
            track_area,
        );
    }
    player_queue(frame, queue, state, &next, theme);
}

fn player_track_header(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &Dashboard,
    track: &LibraryTrack,
    theme: Theme,
) {
    let info = if area.height >= 4 && area.width >= 34 {
        let [cover, _, info] = Layout::horizontal([
            Constraint::Length(area.height * 2),
            Constraint::Length(2),
            Constraint::Min(1),
        ])
        .areas(area);
        if !state.artwork.render(frame, cover, track) {
            frame.render_widget(
                Line::styled("♪", theme.emphasis()).centered(),
                Rect::new(cover.x, cover.y + cover.height / 2, cover.width, 1),
            );
        }
        let inset = info.height.saturating_sub(4) / 2;
        Rect::new(info.x, info.y + inset, info.width, info.height - inset)
    } else {
        area
    };
    let title = Line::styled(clean_text(&track.title), theme.emphasis());
    let title_rows = if title.width() > usize::from(info.width) && info.height >= 3 {
        2
    } else {
        1
    };
    let [name, credits] =
        Layout::vertical([Constraint::Length(title_rows), Constraint::Min(0)]).areas(info);
    frame.render_widget(Paragraph::new(title).wrap(Wrap { trim: true }), name);
    let mut lines = vec![Line::styled(clean_text(&track.artist), theme.muted)];
    if !track.album.is_empty() && track.album != track.title {
        lines.push(Line::styled(clean_text(&track.album), theme.muted));
    }
    if !state.player.equalizer.gains.is_flat() {
        lines.push(Line::styled(
            format!("EQ · {}", preset_name(state.player.equalizer)),
            theme.muted,
        ));
    }
    frame.render_widget(Paragraph::new(lines), credits);
}

fn player_queue(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &Dashboard,
    next: &[&LibraryTrack],
    theme: Theme,
) {
    if area.is_empty() {
        return;
    }
    let show_heading = !state.player_queue_expanded || area.height > 1;
    let [heading, tracks] = Layout::vertical([
        Constraint::Length(u16::from(show_heading)),
        Constraint::Min(0),
    ])
    .areas(area);
    let action = if state.player_queue_expanded {
        "u Hide"
    } else {
        "u Queue"
    };
    let [summary, action_area] = Layout::horizontal([
        Constraint::Min(1),
        Constraint::Length(action.len() as u16 + 1),
    ])
    .areas(heading);
    let focused = state.player_focus == PlayerFocus::Queue;
    let label = if state.player_queue_expanded {
        format!("Up next · {}", next.len())
    } else if let Some(track) = next.first() {
        format!(
            "Up next · {} — {}",
            clean_text(&track.title),
            clean_text(&track.artist)
        )
    } else {
        "Up next".into()
    };
    frame.render_widget(
        Line::styled(
            label,
            if focused {
                theme.emphasis()
            } else {
                Style::default().fg(theme.muted)
            },
        ),
        summary,
    );
    frame.render_widget(
        Line::styled(action, theme.accent).right_aligned(),
        action_area,
    );
    if state.player_queue_expanded {
        let selected = (focused && !next.is_empty())
            .then_some(state.player_queue_row.min(next.len().saturating_sub(1)));
        browse_rows(
            frame,
            tracks,
            next.iter()
                .map(|track| format!("{} — {}", track.title, track.artist)),
            selected,
            theme,
            "Queue is empty",
        );
    }
}

fn player_transport(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &Dashboard,
    snapshot: &PlaybackSnapshot,
    theme: Theme,
) {
    let focused = state.player_focus == PlayerFocus::Transport;
    let border = Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(if focused { theme.accent } else { theme.border }));
    let content = if area.height >= 3 {
        let inner = border.inner(area);
        frame.render_widget(border, area);
        inner
    } else {
        area
    };
    let [progress, actions] = Layout::vertical([
        Constraint::Length(u16::from(content.height >= 2)),
        Constraint::Min(1),
    ])
    .areas(content);
    let status = state.player.status_at(snapshot);
    let track = state.player.track_at(snapshot);
    let toggle = if matches!(status, PlaybackStatus::Playing | PlaybackStatus::Loading) {
        "Pause"
    } else {
        "Play"
    };
    let volume = state.player.volume;
    let controls = if actions.width >= 70 {
        format!("[ Prev    Space {toggle}    ] Next    ←/→ Seek    -/+ Vol {volume}%")
    } else if actions.width >= 47 {
        format!("[ Prev   Space {toggle}   ] Next   -/+ Vol {volume}%")
    } else if actions.width >= 29 {
        format!("Space {toggle} · [ ] · Vol {volume}%")
    } else {
        format!("Space {toggle} · Vol {volume}%")
    };
    frame.render_widget(
        Line::styled(
            controls,
            if focused {
                theme.emphasis()
            } else {
                Style::default().fg(theme.accent)
            },
        )
        .centered(),
        actions,
    );
    if status == PlaybackStatus::Failed {
        frame.render_widget(
            Line::styled(
                snapshot
                    .error
                    .as_deref()
                    .map(redact)
                    .unwrap_or_else(|| "Playback failed".into()),
                theme.muted,
            ),
            progress,
        );
        return;
    }
    let Some(track) = track else {
        frame.render_widget(
            Line::styled("No track selected", theme.muted).centered(),
            progress,
        );
        return;
    };
    let position = state.player.position_at(snapshot);
    let duration = Some(track.duration).filter(|duration| duration.is_finite() && *duration > 0.0);
    let elapsed = format!("{} {}", playback_label(status), time(Some(position)));
    let length = time(duration);
    let [elapsed_area, seek, length_area] = Layout::horizontal([
        Constraint::Length(elapsed.len() as u16),
        Constraint::Min(1),
        Constraint::Length(length.len() as u16 + 1),
    ])
    .areas(progress);
    frame.render_widget(Line::styled(elapsed, theme.muted), elapsed_area);
    frame.render_widget(
        Line::styled(length, theme.muted).right_aligned(),
        length_area,
    );
    if let Some(duration) = duration {
        frame.render_widget(
            LineGauge::default()
                .ratio(if position.is_finite() {
                    (position / duration).clamp(0.0, 1.0)
                } else {
                    0.0
                })
                .label("")
                .filled_style(Style::default().fg(theme.accent))
                .unfilled_style(Style::default().fg(theme.border)),
            seek,
        );
    }
}

fn render_lyrics(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &Dashboard,
    theme: Theme,
    position: f64,
    current_track: bool,
) {
    if area.is_empty() {
        return;
    }
    let [heading, lyrics] = Layout::vertical([
        Constraint::Length(u16::from(area.height >= 3)),
        Constraint::Min(1),
    ])
    .areas(area);
    let muted = Style::default().fg(theme.muted);
    frame.render_widget(Line::styled("Lyrics", muted).centered(), heading);
    let visible = usize::from(lyrics.height).min(11);
    let rows = match &state.lyrics {
        Some(PlaybackLyrics::Synced(lines)) if current_track => {
            let current = current_line(lines, position);
            let start = current
                .unwrap_or(0)
                .saturating_sub(visible / 2)
                .min(lines.len().saturating_sub(visible));
            lines
                .iter()
                .enumerate()
                .skip(start)
                .take(visible)
                .map(|(index, line)| {
                    Line::styled(
                        clean_text(&line.text),
                        if Some(index) == current {
                            theme.emphasis()
                        } else {
                            muted
                        },
                    )
                })
                .collect::<Vec<_>>()
        }
        Some(PlaybackLyrics::Plain(text)) if current_track => text
            .lines()
            .skip(state.lyrics_scroll)
            .take(usize::from(lyrics.height))
            .map(|line| Line::styled(clean_text(line), muted))
            .collect(),
        _ => vec![Line::styled(
            if !current_track || state.lyrics_task.is_some() {
                "Looking up lyrics…"
            } else {
                "No lyrics found"
            },
            muted,
        )],
    };
    let offset = lyrics.height.saturating_sub(rows.len() as u16).min(4) / 2;
    let body = Rect::new(
        lyrics.x,
        lyrics.y + offset,
        lyrics.width,
        lyrics.height - offset,
    );
    frame.render_widget(Paragraph::new(rows).centered(), body);
}

fn playback_label(status: PlaybackStatus) -> &'static str {
    match status {
        PlaybackStatus::Idle => "Stopped",
        PlaybackStatus::Loading => "Loading",
        PlaybackStatus::Playing => "Playing",
        PlaybackStatus::Paused => "Paused",
        PlaybackStatus::Finished => "Finished",
        PlaybackStatus::Failed => "Playback failed",
    }
}
