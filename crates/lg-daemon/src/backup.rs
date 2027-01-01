//! Asynchronous daemon backup coordination.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use lg_core::backup::OnDamage;
use parking_lot::Mutex;
use serde::Serialize;

use crate::metrics::Metrics;
use crate::DaemonEngine;

#[derive(Debug, Clone, Serialize)]
pub struct BackupJob {
    pub job_id: String,
    pub name: String,
    pub status: String,
    pub cutoff_lsn: Option<u64>,
    pub files: u64,
    pub bytes: u64,
    pub bundle: Option<String>,
    pub error: Option<String>,
    /// Files the vault can no longer read in full. With a `failed` status
    /// they are why nothing was published; with `completed`, they were
    /// explicitly accepted and the backup is missing those payloads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub damage: Option<lg_core::backup::PayloadDamage>,
}

#[derive(Default)]
struct BackupCompletion {
    status: &'static str,
    cutoff_lsn: Option<u64>,
    files: u64,
    bytes: u64,
    bundle: Option<String>,
    error: Option<String>,
    damage: Option<lg_core::backup::PayloadDamage>,
}

const MAX_COMPLETED_BACKUP_JOBS: usize = 64;

struct ActiveBackupGuard {
    active: Arc<AtomicBool>,
    jobs: Arc<Mutex<BackupJobs>>,
    job_id: String,
    finished: bool,
}

impl Drop for ActiveBackupGuard {
    fn drop(&mut self) {
        if !self.finished {
            let mut jobs = self.jobs.lock();
            if let Some(job) = jobs.by_id.get_mut(&self.job_id) {
                job.status = "failed".to_string();
                job.error = Some("backup worker terminated unexpectedly".to_string());
            }
            jobs.prune_completed();
            self.active.store(false, Ordering::Release);
        }
    }
}

#[derive(Default)]
struct BackupJobs {
    by_id: std::collections::HashMap<String, BackupJob>,
    order: std::collections::VecDeque<String>,
}

impl BackupJobs {
    fn insert(&mut self, job_id: String, job: BackupJob) {
        self.by_id.insert(job_id.clone(), job);
        self.order.push_back(job_id);
        self.prune_completed();
    }

    fn prune_completed(&mut self) {
        while self.by_id.len() > MAX_COMPLETED_BACKUP_JOBS {
            let Some(pos) = self.order.iter().position(|id| {
                self.by_id
                    .get(id)
                    .is_some_and(|job| job.status != "running")
            }) else {
                break;
            };
            if let Some(evicted) = self.order.remove(pos) {
                self.by_id.remove(&evicted);
            }
        }
    }
}

pub struct BackupManager {
    root: PathBuf,
    active: Arc<AtomicBool>,
    next_id: Arc<AtomicU64>,
    jobs: Arc<Mutex<BackupJobs>>,
    metrics: Arc<Metrics>,
}

impl BackupManager {
    pub fn new(root: impl Into<PathBuf>, metrics: Arc<Metrics>) -> Self {
        Self {
            root: root.into(),
            active: Arc::new(AtomicBool::new(false)),
            next_id: Arc::new(AtomicU64::new(1)),
            jobs: Arc::new(Mutex::new(BackupJobs::default())),
            metrics,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn start(
        &self,
        engine: Arc<parking_lot::Mutex<DaemonEngine>>,
        name: String,
        on_damage: OnDamage,
        actor_account_id: Option<String>,
    ) -> Result<String, String> {
        lg_core::backup::validate_backup_name(&name).map_err(|error| error.to_string())?;
        if self
            .active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("another backup job is already running".to_string());
        }
        let job_id = format!(
            "bkp_{}_{}",
            self.next_id.fetch_add(1, Ordering::Relaxed),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
        );
        self.jobs.lock().insert(
            job_id.clone(),
            BackupJob {
                job_id: job_id.clone(),
                name: name.clone(),
                status: "running".to_string(),
                cutoff_lsn: None,
                files: 0,
                bytes: 0,
                bundle: None,
                error: None,
                damage: None,
            },
        );
        let manager = Arc::new(self.clone_handle());
        let job_for_task = job_id.clone();
        let root = self.root.clone();
        let actor_for_task = actor_account_id.clone();
        let spawn_result = std::thread::Builder::new()
            .name(format!("lg-backup-{job_id}"))
            .spawn(move || {
                let mut guard = ActiveBackupGuard {
                    active: manager.active.clone(),
                    jobs: manager.jobs.clone(),
                    job_id: job_for_task.clone(),
                    finished: false,
                };
                let result = commit_backup_event(
                    &engine,
                    actor_for_task.as_deref(),
                    "backup.started",
                    "verified backup started",
                )
                .and_then(|_| {
                    let snapshot = {
                        let mut guard = engine.lock();
                        lg_core::backup::capture(&mut *guard)
                    };
                    snapshot.and_then(|snapshot| {
                        lg_core::backup::create_snapshot_with(snapshot, &root, &name, on_damage)
                    })
                });
                match result {
                    Ok((path, manifest, damage)) => {
                        let audit = commit_backup_event(
                            &engine,
                            actor_for_task.as_deref(),
                            "backup.succeeded",
                            "verified backup completed",
                        );
                        manager.finish(
                            &job_for_task,
                            BackupCompletion {
                                status: if audit.is_ok() { "completed" } else { "failed" },
                                cutoff_lsn: Some(manifest.cutoff_lsn),
                                files: manifest.files.len() as u64,
                                bytes: manifest.total_bytes,
                                bundle: Some(path.display().to_string()),
                                error: audit.err().map(|error| error.to_string()),
                                damage: (!damage.is_empty()).then_some(damage),
                            },
                        );
                    }
                    Err(error) => {
                        let _ = commit_backup_event(
                            &engine,
                            actor_for_task.as_deref(),
                            "backup.failed",
                            "verified backup failed",
                        );
                        manager.finish(
                            &job_for_task,
                            BackupCompletion {
                                status: "failed",
                                error: Some(error.to_string()),
                                damage: match error {
                                    lg_core::Error::BackupDamaged { damage } => Some(*damage),
                                    _ => None,
                                },
                                ..BackupCompletion::default()
                            },
                        );
                    }
                }
                guard.finished = true;
            });
        if let Err(error) = spawn_result {
            self.finish(
                &job_id,
                BackupCompletion {
                    status: "failed",
                    error: Some(format!("failed to spawn backup thread: {error}")),
                    ..BackupCompletion::default()
                },
            );
            return Err(format!("failed to spawn backup thread: {error}"));
        }
        Ok(job_id)
    }

    pub fn status(&self, job_id: &str) -> Option<BackupJob> {
        self.jobs.lock().by_id.get(job_id).cloned()
    }

    fn clone_handle(&self) -> Self {
        // The task needs a handle with the same shared state. This method is
        // only used internally after the state has been placed in an Arc.
        Self {
            root: self.root.clone(),
            active: self.active.clone(),
            next_id: self.next_id.clone(),
            jobs: self.jobs.clone(),
            metrics: self.metrics.clone(),
        }
    }

    fn finish(&self, job_id: &str, completion: BackupCompletion) {
        let mut jobs = self.jobs.lock();
        if let Some(job) = jobs.by_id.get_mut(job_id) {
            job.status = completion.status.to_string();
            job.cutoff_lsn = completion.cutoff_lsn;
            job.files = completion.files;
            job.bytes = completion.bytes;
            job.bundle = completion.bundle;
            job.error = completion.error;
            job.damage = completion.damage;
        }
        jobs.prune_completed();
        drop(jobs);
        self.active.store(false, Ordering::Release);
        Metrics::incr(&self.metrics.backup_outcomes, 1);
    }
}

fn commit_backup_event(
    engine: &Arc<parking_lot::Mutex<DaemonEngine>>,
    actor_account_id: Option<&str>,
    action: &str,
    detail: &str,
) -> Result<(), lg_core::Error> {
    let event = crate::auth::security_event(actor_account_id, None, None, action, detail)?;
    let mut guard = engine.lock();
    guard.commit_security_event(event)?;
    Ok(())
}
