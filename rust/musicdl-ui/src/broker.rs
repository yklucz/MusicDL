use crate::modal::{Modal, PromptKind, PromptReply};
use async_trait::async_trait;
use musicdl_core::{
    error::{Error, Result},
    prompts::{Choice, MetadataProgress, PromptPort},
};
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub struct PromptRequest {
    pub modal: Modal,
    pub reply: oneshot::Sender<Result<PromptReply>>,
}
pub(crate) enum UiEvent {
    Prompt(PromptRequest),
    Note(String),
    Update(Option<String>),
    Metadata(Option<MetadataProgress>),
    Refresh,
    QueueAction(Result<String>),
    SettingsSaved(Result<musicdl_core::settings::Settings>),
    SettingsChecked(Vec<musicdl_engine::doctor::DoctorCheck>),
    Finished {
        result: Result<()>,
        metadata: bool,
    },
    Snapshot(Result<crate::dashboard::DownloadSnapshot>),
    Library {
        query: crate::dashboard::LibraryQuery,
        result: Result<Option<crate::dashboard::LibrarySnapshot>>,
    },
    Artwork {
        key: crate::artwork::CoverKey,
        image: Option<image::DynamicImage>,
    },
    Lyrics {
        cancel: CancellationToken,
        result: Option<musicdl_media::lyrics::PlaybackLyrics>,
    },
    TuneTrack(Result<Option<musicdl_core::types::LibraryTrack>>),
    TunedPreview {
        ticket: u64,
        result: Result<crate::tune::PreparedPreview>,
    },
    ExportDestination(
        Result<std::path::PathBuf>,
        musicdl_core::types::LibraryTrack,
        musicdl_media::audio::TuneOptions,
    ),
    TuneExported(Result<musicdl_core::types::LibraryTrack>),
}

pub struct PromptBroker {
    pub(crate) events: mpsc::UnboundedSender<UiEvent>,
    cancel: CancellationToken,
    serial: Mutex<()>,
}

impl PromptBroker {
    pub(crate) fn new(
        events: mpsc::UnboundedSender<UiEvent>,
        cancel: CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            events,
            cancel,
            serial: Mutex::new(()),
        })
    }
    async fn ask(
        &self,
        kind: PromptKind,
        message: &str,
        options: &[Choice],
        initial: &str,
        selected: &[String],
    ) -> Result<PromptReply> {
        let _serial = tokio::select! {_ = self.cancel.cancelled()=>return Err(Error::cancelled()),guard=self.serial.lock()=>guard};
        let (reply, received) = oneshot::channel();
        self.events
            .send(UiEvent::Prompt(PromptRequest {
                modal: Modal::new(
                    kind,
                    message.into(),
                    options.to_vec(),
                    initial.into(),
                    selected.to_vec(),
                ),
                reply,
            }))
            .map_err(|_| Error::cancelled())?;
        tokio::select! {_ = self.cancel.cancelled()=>Err(Error::cancelled()),result=received=>result.map_err(|_|Error::cancelled())?}
    }
}

#[async_trait]
impl PromptPort for PromptBroker {
    fn interactive(&self) -> bool {
        true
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
            PromptReply::Text(value) => Ok(value),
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
            PromptReply::Values(value) => Ok(value),
            _ => Err(Error::new("PROMPT", "Invalid multiselect reply.")),
        }
    }
    async fn confirm(&self, message: &str, initial: bool) -> Result<bool> {
        let options = vec![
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
            .await?
        {
            PromptReply::Confirm(value) => Ok(value),
            _ => Err(Error::new("PROMPT", "Invalid confirmation reply.")),
        }
    }
    async fn text(&self, message: &str, initial: &str) -> Result<String> {
        match self
            .ask(PromptKind::Text, message, &[], initial, &[])
            .await?
        {
            PromptReply::Text(value) => Ok(value),
            _ => Err(Error::new("PROMPT", "Invalid text reply.")),
        }
    }
    fn note(&self, message: &str) {
        let _ = self.events.send(UiEvent::Note(message.into()));
    }
    fn metadata(&self, value: Option<MetadataProgress>) {
        let _ = self.events.send(UiEvent::Metadata(value));
    }
}
