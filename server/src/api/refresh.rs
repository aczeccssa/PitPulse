use std::{
    collections::{HashMap, VecDeque},
    hash::{Hash, Hasher},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{Path, State},
    http::{StatusCode, header::LOCATION},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify, oneshot};

use crate::{app_state::AppState, error::ApiError};

/// How long a manual refresh request waits for its queue job before it answers
/// `202 Accepted` with a pollable job id. Kept well below the 60 s reverse
/// proxy timeout so an occupied worker can never turn into an empty reply.
const MANUAL_REFRESH_WAIT: Duration = Duration::from_secs(15);
/// Finished jobs stay queryable so a client that saw `202` can read the result.
const JOB_RETENTION: Duration = Duration::from_secs(15 * 60);
const JOB_LIMIT: usize = 128;

pub async fn refresh(
    State(state): State<AppState>,
    Json(request): Json<RefreshRequest>,
) -> Result<Response, ApiError> {
    if !(1950..=9999).contains(&request.season) {
        return Err(ApiError::InvalidQuery {
            field: "season".to_string(),
            error: "season must be between 1950 and 9999".to_string(),
        });
    }
    match request.target {
        RefreshTarget::Results => {
            let Some(session_id) = request.session_id.as_deref() else {
                return Err(ApiError::InvalidQuery {
                    field: "sessionId".to_string(),
                    error: "sessionId is required for results refresh".to_string(),
                });
            };
            let sessions = state.database.calendar(Some(request.season)).await?.0;
            if !sessions.iter().any(|meeting| {
                meeting
                    .sessions
                    .iter()
                    .any(|session| session.id == session_id)
            }) {
                return Err(ApiError::NotFound);
            }
        }
        _ if request.session_id.is_some() => {
            return Err(ApiError::InvalidQuery {
                field: "sessionId".to_string(),
                error: "sessionId is only valid for results refresh".to_string(),
            });
        }
        _ => {}
    }
    if state.database.uses_central_season_data() {
        #[cfg(unix)]
        if let Some(publisher) = &state.publisher {
            use crate::publisher_bridge::RefreshOutcome;
            return match publisher.refresh(&request).await? {
                RefreshOutcome::Completed(event) => {
                    Ok((StatusCode::OK, Json(event)).into_response())
                }
                // The publisher is still working. Hand its job to the client
                // instead of waiting here: the reader cannot outlive the
                // reverse-proxy timeout, and its own status route proxies the
                // job below.
                RefreshOutcome::Accepted(job) => Ok(accepted(job)),
            };
        }
        return Err(ApiError::RefreshUnavailable);
    }
    run_manual_refresh(&state.refresh_queue, request).await
}

/// Queue a manual refresh and wait a bounded time for it. Fast refreshes keep
/// the original `200 OK` body; a job still running after [`MANUAL_REFRESH_WAIT`]
/// answers `202 Accepted` with a `statusUrl` the caller can poll.
pub(crate) async fn run_manual_refresh(
    queue: &RefreshQueue,
    request: RefreshRequest,
) -> Result<Response, ApiError> {
    let (job_id, completion) = queue
        .enqueue_manual(request)
        .await
        .map_err(|_| ApiError::RefreshQueueFull)?;
    match tokio::time::timeout(MANUAL_REFRESH_WAIT, completion).await {
        Ok(Ok(event)) => Ok((StatusCode::OK, Json(event)).into_response()),
        Ok(Err(_)) => Err(ApiError::RefreshUnavailable),
        Err(_) => {
            let status = queue
                .status(&job_id)
                .await
                .ok_or(ApiError::RefreshUnavailable)?;
            Ok(accepted(status))
        }
    }
}

pub async fn refresh_status(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
) -> Result<Json<RefreshJobStatus>, ApiError> {
    if let Some(status) = state.refresh_queue.status(&job_id).await {
        return Ok(Json(status));
    }
    // Central mode has no local refresh queue; the job lives in the publisher
    // and the status URL the client was handed points back at this route.
    #[cfg(unix)]
    if state.database.uses_central_season_data()
        && let Some(publisher) = &state.publisher
        && let Some(status) = publisher.refresh_status(&job_id).await?
    {
        return Ok(Json(status));
    }
    Err(ApiError::NotFound)
}

fn accepted(status: RefreshJobStatus) -> Response {
    let location = status.status_url.clone();
    let mut response = (StatusCode::ACCEPTED, Json(status)).into_response();
    if let Ok(value) = location.parse() {
        response.headers_mut().insert(LOCATION, value);
    }
    response
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub enum RefreshTarget {
    Calendar,
    Results,
    Standings,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RefreshRequest {
    pub season: i64,
    pub target: RefreshTarget,
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RefreshStatus {
    Queued,
    InProgress,
    Completed,
    Partial,
    Failed,
    RateLimited,
}

impl RefreshStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Queued | Self::InProgress)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DataRefreshEvent {
    pub target: RefreshTarget,
    pub season: i64,
    pub session_id: Option<String>,
    pub status: RefreshStatus,
    pub updated_at: String,
    pub retry_after: Option<String>,
}

/// Pollable view of a manual refresh job. `202 Accepted` and
/// `GET /api/v1/refresh/{jobId}` share this body.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RefreshJobStatus {
    pub job_id: String,
    pub target: RefreshTarget,
    pub season: i64,
    pub session_id: Option<String>,
    pub status: RefreshStatus,
    pub updated_at: Option<String>,
    pub retry_after: Option<String>,
    pub status_url: String,
}

impl RefreshJobStatus {
    fn queued(request: &RefreshRequest, job_id: &str) -> Self {
        Self {
            job_id: job_id.to_owned(),
            target: request.target,
            season: request.season,
            session_id: request.session_id.clone(),
            status: RefreshStatus::Queued,
            updated_at: None,
            retry_after: None,
            status_url: job_url(job_id),
        }
    }

    pub fn into_event(self) -> DataRefreshEvent {
        DataRefreshEvent {
            target: self.target,
            season: self.season,
            session_id: self.session_id,
            status: self.status,
            updated_at: self.updated_at.unwrap_or_default(),
            retry_after: self.retry_after,
        }
    }
}

fn job_url(job_id: &str) -> String {
    format!("/api/v1/refresh/{job_id}")
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RefreshKey(i64, RefreshTarget, Option<String>);

impl RefreshRequest {
    fn key(&self) -> RefreshKey {
        RefreshKey(
            self.season,
            self.target,
            (self.target == RefreshTarget::Results)
                .then(|| self.session_id.clone())
                .flatten(),
        )
    }
}

struct PendingRefresh {
    id: Option<String>,
    request: RefreshRequest,
    waiters: Vec<oneshot::Sender<DataRefreshEvent>>,
    manual: bool,
}

#[derive(Default)]
struct QueueState {
    manual: VecDeque<PendingRefresh>,
    background: VecDeque<PendingRefresh>,
    running: HashMap<RefreshKey, RunningRefresh>,
}

struct RunningRefresh {
    id: Option<String>,
    request: RefreshRequest,
    waiters: Vec<oneshot::Sender<DataRefreshEvent>>,
    manual: bool,
}

struct JobRecord {
    status: RefreshJobStatus,
    finished_at: Option<Instant>,
}

#[derive(Default)]
struct JobRegistry {
    entries: HashMap<String, JobRecord>,
    finished: VecDeque<String>,
}

impl JobRegistry {
    fn prune(&mut self) {
        while self.finished.len() > JOB_LIMIT {
            if let Some(id) = self.finished.pop_front() {
                self.entries.remove(&id);
            }
        }
        let expired: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, record)| {
                record
                    .finished_at
                    .is_some_and(|at| at.elapsed() > JOB_RETENTION)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            self.entries.remove(&id);
            self.finished.retain(|queued| *queued != id);
        }
    }

    fn queued(&mut self, request: &RefreshRequest, job_id: &str) {
        self.entries.insert(
            job_id.to_owned(),
            JobRecord {
                status: RefreshJobStatus::queued(request, job_id),
                finished_at: None,
            },
        );
    }

    fn running(&mut self, job_id: &str) {
        if let Some(record) = self.entries.get_mut(job_id) {
            record.status.status = RefreshStatus::InProgress;
        }
    }

    fn finished(&mut self, job_id: &str, event: &DataRefreshEvent) {
        if let Some(record) = self.entries.get_mut(job_id) {
            record.status.status = event.status;
            record.status.updated_at = Some(event.updated_at.clone());
            record.status.retry_after = event.retry_after.clone();
            record.finished_at = Some(Instant::now());
            self.finished.push_back(job_id.to_owned());
        }
        self.prune();
    }
}

#[derive(Clone, Default)]
pub struct RefreshQueue {
    state: Arc<Mutex<QueueState>>,
    jobs: Arc<Mutex<JobRegistry>>,
    notify: Arc<Notify>,
}

pub struct RefreshJob {
    pub id: Option<String>,
    pub request: RefreshRequest,
    pub manual: bool,
    key: RefreshKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueFull;

static JOB_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn new_job_id() -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default()
        .hash(&mut hasher);
    JOB_SEQUENCE
        .fetch_add(1, Ordering::Relaxed)
        .hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

impl RefreshQueue {
    /// Returns the job id plus a completion receiver. Requests that merge into
    /// an already queued or running job share that job's id.
    pub async fn enqueue_manual(
        &self,
        request: RefreshRequest,
    ) -> Result<(String, oneshot::Receiver<DataRefreshEvent>), QueueFull> {
        let (sender, receiver) = oneshot::channel();
        let key = request.key();
        let mut state = self.state.lock().await;
        if let Some(running) = state.running.get_mut(&key) {
            let job_id = match running.id.clone() {
                Some(id) => id,
                None => {
                    let id = new_job_id();
                    running.id = Some(id.clone());
                    let request = running.request.clone();
                    self.jobs.lock().await.queued(&request, &id);
                    self.jobs.lock().await.running(&id);
                    id
                }
            };
            running.waiters.push(sender);
            running.manual = true;
            return Ok((job_id, receiver));
        }
        if let Some(pending) = state.manual.iter_mut().find(|job| job.request.key() == key) {
            let job_id = pending
                .id
                .clone()
                .expect("queued manual refresh carries a job id");
            pending.waiters.push(sender);
            return Ok((job_id, receiver));
        }
        if let Some(index) = state
            .background
            .iter()
            .position(|job| job.request.key() == key)
        {
            let mut pending = state.background.remove(index).expect("queued job exists");
            let job_id = pending.id.clone().unwrap_or_else(new_job_id);
            pending.id = Some(job_id.clone());
            pending.manual = true;
            pending.waiters.push(sender);
            let request = pending.request.clone();
            state.manual.push_back(pending);
            drop(state);
            let mut jobs = self.jobs.lock().await;
            jobs.queued(&request, &job_id);
            drop(jobs);
            self.notify.notify_one();
            return Ok((job_id, receiver));
        }
        if state.manual.len() + state.background.len() >= 32 {
            return Err(QueueFull);
        }
        let job_id = new_job_id();
        state.manual.push_back(PendingRefresh {
            id: Some(job_id.clone()),
            request: request.clone(),
            waiters: vec![sender],
            manual: true,
        });
        drop(state);
        self.jobs.lock().await.queued(&request, &job_id);
        self.notify.notify_one();
        Ok((job_id, receiver))
    }

    pub async fn enqueue_background(&self, request: RefreshRequest) {
        let key = request.key();
        let mut state = self.state.lock().await;
        if state.running.contains_key(&key)
            || state.manual.iter().any(|job| job.request.key() == key)
            || state.background.iter().any(|job| job.request.key() == key)
            || state.manual.len() + state.background.len() >= 32
        {
            return;
        }
        state.background.push_back(PendingRefresh {
            id: None,
            request,
            waiters: Vec::new(),
            manual: false,
        });
        drop(state);
        self.notify.notify_one();
    }

    pub async fn next(&self) -> RefreshJob {
        loop {
            let notified = self.notify.notified();
            let mut state = self.state.lock().await;
            let pending = state
                .manual
                .pop_front()
                .or_else(|| state.background.pop_front());
            if let Some(pending) = pending {
                let key = pending.request.key();
                state.running.insert(
                    key.clone(),
                    RunningRefresh {
                        id: pending.id.clone(),
                        request: pending.request.clone(),
                        waiters: pending.waiters,
                        manual: pending.manual,
                    },
                );
                let job = RefreshJob {
                    id: pending.id,
                    request: pending.request,
                    manual: pending.manual,
                    key,
                };
                drop(state);
                if let Some(id) = &job.id {
                    self.jobs.lock().await.running(id);
                }
                return job;
            }
            drop(state);
            notified.await;
        }
    }

    pub async fn finish(&self, job: RefreshJob, event: DataRefreshEvent) -> bool {
        let running = self.state.lock().await.running.remove(&job.key);
        // A manual request that merged into this job after `next()` handed it
        // to the worker mints an id on the running entry, not on `job`; finish
        // whichever id the job is actually registered under.
        let job_id = job
            .id
            .clone()
            .or_else(|| running.as_ref().and_then(|running| running.id.clone()));
        let (waiters, manual) = match running {
            Some(running) => (running.waiters, running.manual),
            None => (Vec::new(), job.manual),
        };
        if let Some(id) = &job_id {
            self.jobs.lock().await.finished(id, &event);
        }
        for waiter in waiters {
            let _ = waiter.send(event.clone());
        }
        manual
    }

    pub async fn status(&self, job_id: &str) -> Option<RefreshJobStatus> {
        let mut jobs = self.jobs.lock().await;
        jobs.prune();
        jobs.entries.get(job_id).map(|record| record.status.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(target: RefreshTarget) -> RefreshRequest {
        RefreshRequest {
            season: 2026,
            target,
            session_id: None,
        }
    }

    fn event(target: RefreshTarget) -> DataRefreshEvent {
        DataRefreshEvent {
            target,
            season: 2026,
            session_id: None,
            status: RefreshStatus::Completed,
            updated_at: "2026-10-12T00:00:00Z".into(),
            retry_after: None,
        }
    }

    #[tokio::test]
    async fn test_refresh_queue_prioritizes_manual_and_merges_same_target() {
        let queue = RefreshQueue::default();
        queue
            .enqueue_background(request(RefreshTarget::Standings))
            .await;
        let (_, first) = queue
            .enqueue_manual(request(RefreshTarget::Calendar))
            .await
            .unwrap();
        let (_, second) = queue
            .enqueue_manual(request(RefreshTarget::Calendar))
            .await
            .unwrap();

        let job = queue.next().await;
        assert!(job.manual);
        assert_eq!(job.request.target, RefreshTarget::Calendar);
        queue.finish(job, event(RefreshTarget::Calendar)).await;
        assert_eq!(first.await.unwrap().status, RefreshStatus::Completed);
        assert_eq!(second.await.unwrap().status, RefreshStatus::Completed);

        let background = queue.next().await;
        assert!(!background.manual);
        assert_eq!(background.request.target, RefreshTarget::Standings);
    }

    #[tokio::test]
    async fn test_refresh_queue_merges_requests_while_job_is_running() {
        let queue = RefreshQueue::default();
        let (first_id, first) = queue
            .enqueue_manual(request(RefreshTarget::Calendar))
            .await
            .unwrap();
        let job = queue.next().await;
        let (second_id, second) = queue
            .enqueue_manual(request(RefreshTarget::Calendar))
            .await
            .unwrap();
        assert_eq!(first_id, second_id);
        assert!(queue.finish(job, event(RefreshTarget::Calendar)).await);
        assert_eq!(first.await.unwrap(), second.await.unwrap());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), queue.next())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_manual_refresh_job_is_pollable_from_queue_to_completion() {
        let queue = RefreshQueue::default();
        let (job_id, completion) = queue
            .enqueue_manual(request(RefreshTarget::Calendar))
            .await
            .unwrap();
        let queued = queue.status(&job_id).await.expect("job is registered");
        assert_eq!(queued.status, RefreshStatus::Queued);
        assert_eq!(queued.status_url, format!("/api/v1/refresh/{job_id}"));
        assert!(queued.updated_at.is_none());

        let job = queue.next().await;
        assert_eq!(job.id.as_deref(), Some(job_id.as_str()));
        assert_eq!(
            queue.status(&job_id).await.unwrap().status,
            RefreshStatus::InProgress
        );

        queue.finish(job, event(RefreshTarget::Calendar)).await;
        assert_eq!(completion.await.unwrap().status, RefreshStatus::Completed);
        let completed = queue.status(&job_id).await.expect("job is retained");
        assert_eq!(completed.status, RefreshStatus::Completed);
        assert_eq!(
            completed.updated_at.as_deref(),
            Some("2026-10-12T00:00:00Z")
        );
        assert_eq!(completed.into_event().status, RefreshStatus::Completed);
    }

    #[tokio::test]
    async fn test_background_job_promoted_by_manual_request_gets_a_job_id() {
        let queue = RefreshQueue::default();
        queue
            .enqueue_background(request(RefreshTarget::Standings))
            .await;
        let (job_id, completion) = queue
            .enqueue_manual(request(RefreshTarget::Standings))
            .await
            .unwrap();
        assert!(!job_id.is_empty());
        assert_eq!(
            queue.status(&job_id).await.unwrap().status,
            RefreshStatus::Queued
        );
        let job = queue.next().await;
        assert!(job.manual);
        queue.finish(job, event(RefreshTarget::Standings)).await;
        assert_eq!(completion.await.unwrap().status, RefreshStatus::Completed);
    }

    #[tokio::test]
    async fn test_manual_refresh_merged_into_running_background_job_finishes_its_registry_entry() {
        let queue = RefreshQueue::default();
        queue
            .enqueue_background(request(RefreshTarget::Calendar))
            .await;
        let job = queue.next().await;
        assert!(job.id.is_none(), "background job carries no id");
        let (job_id, completion) = queue
            .enqueue_manual(request(RefreshTarget::Calendar))
            .await
            .unwrap();
        assert_eq!(
            queue.status(&job_id).await.unwrap().status,
            RefreshStatus::InProgress
        );
        assert!(queue.finish(job, event(RefreshTarget::Calendar)).await);
        assert_eq!(completion.await.unwrap().status, RefreshStatus::Completed);
        let completed = queue.status(&job_id).await.expect("job is retained");
        assert_eq!(completed.status, RefreshStatus::Completed);
        assert_eq!(
            completed.updated_at.as_deref(),
            Some("2026-10-12T00:00:00Z")
        );
    }

    #[tokio::test]
    async fn test_unknown_refresh_job_status_is_missing() {
        let queue = RefreshQueue::default();
        assert!(queue.status("missing").await.is_none());
    }

    #[test]
    fn test_refresh_status_terminality() {
        for status in [
            RefreshStatus::Completed,
            RefreshStatus::Partial,
            RefreshStatus::Failed,
            RefreshStatus::RateLimited,
        ] {
            assert!(status.is_terminal());
        }
        assert!(!RefreshStatus::Queued.is_terminal());
        assert!(!RefreshStatus::InProgress.is_terminal());
    }
}
