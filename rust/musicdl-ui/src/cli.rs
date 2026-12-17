use crate::{
    modal::{Modal, PromptKind, PromptReply},
    terminal::TerminalGuard,
};
use async_trait::async_trait;
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use musicdl_core::{
    error::{Error, Result},
    prompts::{Choice, MetadataProgress, PromptPort},
    safety::clean_text,
};
use musicdl_media::spotify::metadata_status;
use std::{
    io::{self, IsTerminal, Write},
    sync::Mutex as StdMutex,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct ProgressState {
    last: Option<Instant>,
    spinner: bool,
}
pub struct CliPrompts {
    interactive: bool,
    cancel: CancellationToken,
    serial: Mutex<()>,
    progress: StdMutex<ProgressState>,
}
impl Default for CliPrompts {
    fn default() -> Self {
        Self::new()
    }
}
impl CliPrompts {
    pub fn new() -> Self {
        Self {
            interactive: io::stdin().is_terminal() && io::stdout().is_terminal(),
            cancel: CancellationToken::new(),
            serial: Mutex::new(()),
            progress: StdMutex::new(ProgressState::default()),
        }
    }
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }
    fn clear_progress(&self) {
        if let Ok(mut state) = self.progress.lock()
            && state.spinner
        {
            let _ = write!(io::stderr(), "\r\x1b[2K");
            let _ = io::stderr().flush();
            state.spinner = false;
        }
    }
    async fn ask(
        &self,
        kind: PromptKind,
        message: &str,
        options: &[Choice],
        initial: &str,
        selected: &[String],
    ) -> Result<PromptReply> {
        if !self.interactive {
            return Err(Error::new(
                "INTERACTIVE_REQUIRED",
                "This action needs an interactive terminal. Use explicit CLI flags.",
            ));
        }
        let _serial = tokio::select! {_=self.cancel.cancelled()=>return Err(Error::cancelled()),guard=self.serial.lock()=>guard};
        self.clear_progress();
        let modal = Modal::new(
            kind,
            clean_text(message),
            options
                .iter()
                .map(|o| Choice {
                    value: o.value.clone(),
                    label: clean_text(&o.label),
                    hint: o.hint.as_ref().map(|h| clean_text(h)),
                })
                .collect(),
            initial.into(),
            selected.to_vec(),
        );
        let cancel = self.cancel.clone();
        tokio::task::spawn_blocking(move || run_prompt(modal, cancel))
            .await
            .map_err(|e| Error::new("PROMPT", e.to_string()))?
    }
}

fn run_prompt(mut modal: Modal, cancel: CancellationToken) -> Result<PromptReply> {
    let (_guard, mut terminal) = TerminalGuard::enter()?;
    loop {
        if cancel.is_cancelled() {
            return Err(Error::cancelled());
        }
        terminal.draw(|frame| {
            let area = frame.area().inner(ratatui::layout::Margin {
                horizontal: 2,
                vertical: 1,
            });
            crate::render::modal(frame, area, &modal, ratatui::style::Color::Cyan);
        })?;
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        let event = event::read()?;
        if let Event::Key(key) = event
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && key.code == KeyCode::Char('c')
        {
            return Err(Error::cancelled());
        }
        if let Some(reply) = modal.handle(&event) {
            return reply;
        }
    }
}

#[async_trait]
impl PromptPort for CliPrompts {
    fn interactive(&self) -> bool {
        self.interactive
    }
    async fn select(
        &self,
        message: &str,
        options: &[Choice],
        initial: Option<&str>,
    ) -> Result<String> {
        match self
            .ask(
                PromptKind::Select,
                message,
                options,
                initial.unwrap_or_default(),
                &[],
            )
            .await?
        {
            PromptReply::Text(v) => Ok(v),
            _ => Err(Error::new("PROMPT", "Invalid selection reply.")),
        }
    }
    async fn multiselect(
        &self,
        message: &str,
        options: &[Choice],
        initial: &[String],
    ) -> Result<Vec<String>> {
        match self
            .ask(PromptKind::Multiselect, message, options, "", initial)
            .await?
        {
            PromptReply::Values(v) => Ok(v),
            _ => Err(Error::new("PROMPT", "Invalid multiselect reply.")),
        }
    }
    async fn confirm(&self, message: &str, initial: bool) -> Result<bool> {
        let options = [
            Choice {
                value: "yes".into(),
                label: "Yes".into(),
                hint: None,
            },
            Choice {
                value: "no".into(),
                label: "No".into(),
                hint: None,
            },
        ];
        match self
            .ask(
                PromptKind::Confirm,
                message,
                &options,
                if initial { "yes" } else { "no" },
                &[],
            )
            .await
        {
            Ok(PromptReply::Confirm(v)) => Ok(v),
            Err(e) if e.is_cancelled() => Ok(false),
            Err(e) => Err(e),
            _ => Err(Error::new("PROMPT", "Invalid confirmation reply.")),
        }
    }
    async fn text(&self, message: &str, initial: &str) -> Result<String> {
        match self
            .ask(PromptKind::Text, message, &[], initial, &[])
            .await?
        {
            PromptReply::Text(v) => Ok(clean_text(&v)),
            _ => Err(Error::new("PROMPT", "Invalid text reply.")),
        }
    }
    fn note(&self, message: &str) {
        self.clear_progress();
        let _ = writeln!(
            io::stdout(),
            "{}",
            message
                .split('\n')
                .map(clean_text)
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
    fn metadata(&self, value: Option<MetadataProgress>) {
        let Some(value) = value else {
            self.clear_progress();
            return;
        };
        let message = clean_text(&metadata_status(&value));
        let Ok(mut state) = self.progress.lock() else {
            return;
        };
        let terminal = matches!(value.stage.as_str(), "complete" | "failed" | "cancelled");
        if self.interactive && io::stderr().is_terminal() {
            let _ = write!(
                io::stderr(),
                "\r\x1b[2K{message}{}",
                if terminal { "\n" } else { "" }
            );
            let _ = io::stderr().flush();
            state.spinner = !terminal;
        } else if value.stage == "starting"
            || terminal
            || state
                .last
                .is_none_or(|last| last.elapsed() >= Duration::from_secs(5))
        {
            let _ = writeln!(io::stderr(), "{message}");
            state.last = Some(Instant::now());
        }
    }
}
