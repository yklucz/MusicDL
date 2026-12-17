use musicdl_core::types::{HistoryEntry, Job};
use std::collections::VecDeque;
use tui_input::Input;

const SPEED_SAMPLES: usize = 60;
const FRESH_RATE_MS: i64 = 3_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DownloadFocus {
    #[default]
    Input,
    Active,
    Queue,
    Recent,
}

#[derive(Default)]
pub(crate) struct Downloads {
    pub input: Input,
    pub focus: DownloadFocus,
    pub active_row: usize,
    pub queue_row: usize,
    pub recent_row: usize,
    pub speed: VecDeque<Option<u64>>,
}

impl Downloads {
    pub fn move_focus(&mut self, backward: bool) {
        use DownloadFocus::{Active, Input, Queue, Recent};
        self.focus = match (self.focus, backward) {
            (Input, false) | (Queue, true) => Active,
            (Active, false) | (Recent, true) => Queue,
            (Queue, false) | (Input, true) => Recent,
            (Recent, false) | (Active, true) => Input,
        };
    }

    pub fn move_row(&mut self, backward: bool, jobs: &[Job], history: &[HistoryEntry]) {
        let (row, len) = match self.focus {
            DownloadFocus::Input => return,
            DownloadFocus::Active => (&mut self.active_row, active_jobs(jobs).count()),
            DownloadFocus::Queue => (&mut self.queue_row, queued_jobs(jobs).count()),
            DownloadFocus::Recent => (&mut self.recent_row, history.len()),
        };
        move_row(row, backward, len);
    }

    pub fn selected_job<'a>(&self, jobs: &'a [Job]) -> Option<&'a Job> {
        match self.focus {
            DownloadFocus::Active => active_jobs(jobs).nth(self.active_row),
            DownloadFocus::Queue => queued_jobs(jobs).nth(self.queue_row),
            _ => None,
        }
    }

    pub fn refresh_selection(
        &mut self,
        previous: &[Job],
        updated: &[Job],
        previous_history: &[HistoryEntry],
        updated_history: &[HistoryEntry],
    ) {
        let active_id = active_jobs(previous).nth(self.active_row).map(|j| &j.id);
        let queue_id = queued_jobs(previous).nth(self.queue_row).map(|j| &j.id);
        let history_id = previous_history.get(self.recent_row).map(|entry| entry.id);
        self.active_row = active_jobs(updated)
            .position(|j| Some(&j.id) == active_id)
            .unwrap_or_else(|| {
                self.active_row
                    .min(active_jobs(updated).count().saturating_sub(1))
            });
        self.queue_row = queued_jobs(updated)
            .position(|j| Some(&j.id) == queue_id)
            .unwrap_or_else(|| {
                self.queue_row
                    .min(queued_jobs(updated).count().saturating_sub(1))
            });
        self.recent_row = updated_history
            .iter()
            .position(|entry| Some(entry.id) == history_id)
            .unwrap_or_else(|| self.recent_row.min(updated_history.len().saturating_sub(1)));
    }

    pub fn record_speed(&mut self, jobs: &[Job], now: i64) {
        let measured = jobs
            .iter()
            .filter_map(|job| recent_rate(job, now))
            .reduce(|total, rate| total + rate);
        if self.speed.len() == SPEED_SAMPLES {
            self.speed.pop_front();
        }
        self.speed
            .push_back(measured.map(|rate| rate.round() as u64));
    }
}

pub(crate) fn active_jobs(jobs: &[Job]) -> impl Iterator<Item = &Job> {
    jobs.iter()
        .filter(|job| matches!(job.status.as_str(), "downloading" | "processing"))
}

pub(crate) fn queued_jobs(jobs: &[Job]) -> impl Iterator<Item = &Job> {
    jobs.iter().filter(|job| {
        matches!(
            job.status.as_str(),
            "queued" | "retrying" | "failed" | "cancelled"
        )
    })
}

pub(crate) fn recent_rate(job: &Job, now: i64) -> Option<f64> {
    if job.status != "downloading"
        || !(0..=FRESH_RATE_MS).contains(&now.saturating_sub(job.updated_at))
    {
        return None;
    }
    job.progress
        .as_ref()
        .filter(|progress| progress.stage == "downloading")?
        .speed
        .filter(|rate| rate.is_finite() && *rate >= 0.0)
}

pub(crate) fn move_row(row: &mut usize, backward: bool, len: usize) {
    *row = if backward {
        row.saturating_sub(1)
    } else {
        row.saturating_add(1)
    }
    .min(len.saturating_sub(1));
}

#[cfg(test)]
mod tests {
    use super::*;
    use musicdl_core::types::Progress;

    fn download(status: &str, speed: Option<f64>, updated_at: i64) -> Job {
        Job {
            status: status.into(),
            progress: Some(Progress {
                speed,
                stage: "downloading".into(),
                ..Progress::default()
            }),
            updated_at,
            ..Job::default()
        }
    }

    #[test]
    fn aggregates_fresh_transfers_and_keeps_gaps_in_a_bounded_graph() {
        let jobs = [
            download("downloading", Some(120_000.0), 10_000),
            download("downloading", Some(230_000.0), 10_100),
            download("processing", Some(90_000.0), 10_001),
            download("retrying", Some(80_000.0), 10_001),
            download("downloading", Some(70_000.0), 1),
            download("downloading", Some(f64::NAN), 10_001),
        ];
        let mut downloads = Downloads::default();
        downloads.record_speed(&jobs, 10_200);
        downloads.record_speed(&jobs, 15_200);
        assert_eq!(downloads.speed, [Some(350_000), None]);
        for t in 16..=76 {
            downloads.record_speed(&[], t * 1_000);
        }
        assert_eq!(downloads.speed.len(), 60);
        assert!(downloads.speed.iter().all(Option::is_none));
    }
}
