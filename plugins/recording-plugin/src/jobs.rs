//! What became of the cuts that were queued.
//!
//! A job is kept while it is queued or runs. When it has finished, its outcome is kept for a
//! while, so whoever queued it can ask; its recording stays, whatever happens to the job.
use bmux_recording_plugin_api::recording_types::{RecordingJob, RecordingJobStatus};
use std::collections::BTreeMap;
use std::time::Duration;
use switchy_time::Instant;
use switchy_uuid::Uuid;

/// How long the outcome of a finished job is kept.
const FINISHED_JOB_AGE: Duration = Duration::from_hours(1);
/// How many outcomes of finished jobs are kept: the latest.
const FINISHED_JOBS: usize = 128;

#[derive(Debug, Default)]
pub(crate) struct JobBook {
    jobs: BTreeMap<Uuid, Entry>,
    finished: u64,
}

#[derive(Debug)]
struct Entry {
    job: RecordingJob,
    /// When the job finished, and how many finished before it.
    finished: Option<(Instant, u64)>,
}

impl JobBook {
    /// Add or replace a job, at `now`.
    pub(crate) fn put(&mut self, job: RecordingJob, now: Instant) {
        let finished = matches!(
            job.status,
            RecordingJobStatus::Completed | RecordingJobStatus::Failed
        )
        .then(|| {
            self.finished += 1;
            (now, self.finished)
        });
        self.jobs.insert(job.id, Entry { job, finished });
        self.expire(now);
    }

    pub(crate) fn get(&mut self, id: Uuid, now: Instant) -> Option<RecordingJob> {
        self.expire(now);
        self.jobs.get(&id).map(|entry| entry.job.clone())
    }

    pub(crate) fn list(&mut self, now: Instant) -> Vec<RecordingJob> {
        self.expire(now);
        self.jobs.values().map(|entry| entry.job.clone()).collect()
    }

    fn expire(&mut self, now: Instant) {
        let oldest_kept = self.finished.saturating_sub(FINISHED_JOBS as u64);
        self.jobs.retain(|_, entry| {
            entry.finished.is_none_or(|(at, order)| {
                order > oldest_kept && now.saturating_duration_since(at) < FINISHED_JOB_AGE
            })
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::new_recording_job;
    use bmux_recording_plugin_api::recording_types::RecordingJobKind;

    fn job(status: RecordingJobStatus) -> RecordingJob {
        let mut job = new_recording_job(RecordingJobKind::Cut);
        job.status = status;
        job
    }

    #[test]
    fn finished_jobs_expire_by_count_and_age_and_others_never() {
        let start = Instant::now();
        let mut book = JobBook::default();
        let running = job(RecordingJobStatus::Exporting);
        book.put(running.clone(), start);
        let finished = (0..=FINISHED_JOBS)
            .map(|_| job(RecordingJobStatus::Completed))
            .collect::<Vec<_>>();
        for job in &finished {
            book.put(job.clone(), start);
        }
        assert_eq!(book.list(start).len(), FINISHED_JOBS + 1);
        assert_eq!(book.get(finished[0].id, start), None, "the oldest goes");
        assert_eq!(
            book.get(finished[1].id, start).as_ref(),
            Some(&finished[1]),
            "the latest stay"
        );

        let failed = job(RecordingJobStatus::Failed);
        book.put(failed.clone(), start + Duration::from_mins(30));
        let later = start + FINISHED_JOB_AGE;
        let mut left = book.list(later);
        left.sort_by_key(|job| job.status == RecordingJobStatus::Failed);
        assert_eq!(left, [running, failed]);
    }
}
