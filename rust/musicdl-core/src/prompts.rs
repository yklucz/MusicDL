use crate::error::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub value: String,
    pub label: String,
    pub hint: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataProgress {
    pub provider: String,
    pub kind: String,
    pub stage: String,
    pub message: String,
    pub elapsed_ms: f64,
    pub reported_tracks: Option<usize>,
    pub received_tracks: Option<usize>,
}

#[async_trait]
pub trait PromptPort: Send + Sync {
    fn interactive(&self) -> bool;
    async fn select(
        &self,
        message: &str,
        options: &[Choice],
        initial: Option<&str>,
    ) -> Result<String>;
    async fn multiselect(
        &self,
        message: &str,
        options: &[Choice],
        initial: &[String],
    ) -> Result<Vec<String>>;
    async fn confirm(&self, message: &str, initial: bool) -> Result<bool>;
    async fn text(&self, message: &str, initial: &str) -> Result<String>;
    fn note(&self, message: &str);
    fn metadata(&self, _value: Option<MetadataProgress>) {}
}
