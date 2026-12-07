use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, Notify, RwLock};
use tokio_util::sync::CancellationToken;

use crate::providers::{BoxStream, DownloadHandle, DriveProvider, UploadSink, RANGE_IGNORED};

use crate::error::{AppError, AppResult};
use crate::paths::unique_path;

pub const EVENT_TRANSFER: &str = "transfer://update";
pub const EVENT_REMOVED: &str = "transfer://removed";
/// Many tasks at once.
///
/// Downloading a folder that holds thousands of files used to announce every
/// task with its own event: the renderer then inserted them one by one into a
/// list that re-rendered each time, which is what made the window freeze after
/// "已加入下载队列 2999 项". One payload per batch keeps that cost linear.
pub const EVENT_TRANSFERS: &str = "transfer://batch";
/// Many removals at once, same reason.
pub const EVENT_REMOVED_MANY: &str = "transfer://removed-many";
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferTask {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub fid: Option<String>,
    pub local_path: String,
    pub remote_dir_fid: Option<String>,
    pub size: u64,
    pub transferred: u64,
    pub speed: f64,
    pub status: String,
    pub error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub rapid: bool,
    /// Bytes the provider has read while preparing the upload (hashing the file,
    /// building the slice list, precreating the remote entry). Non-zero only
    /// while `status == "hashing"`; the upload itself reports through
    /// `transferred`. Lets the list show real progress instead of a bar stuck at
    /// full while Baidu hashes a large file.
    #[serde(default)]
    pub prepared: u64,
    /// How many connections the segmented engine has open right now, and how
    /// many pieces the file was cut into. Zero for a single-stream download and
    /// for uploads. This is the number users ask about when a transfer looks
    /// slow: 1 connection means the drive refused ranges, 256 means the pool is
    /// wide and the bottleneck is upstream.
    #[serde(default)]
    pub connections: u64,
    #[serde(default)]
    pub segments: u64,
    /// Pieces already fetched, out of `segments`. Shows the real granularity of
    /// a multi-connection download, where a progress bar alone hides the fact
    /// that hundreds of pieces are in flight.
    #[serde(default)]
    pub segments_done: u64,
    /// Partial file a download writes into. Kept across a failure so the next
    /// attempt resumes with a Range request instead of starting over, and
    /// removed together with the task so no orphaned `.part` is left behind.
    #[serde(default)]
    pub part_path: Option<String>,
    /// Set for share downloads so a retry can rebuild the request without the
    /// original job payload.
    #[serde(default)]
    pub share: Option<ShareRef>,
    /// Which drive this task talks to (`"quark"`, `"yun139"`, …), for the badge
    /// in the transfer list and for rebuilding the context on retry.
    #[serde(default)]
    pub provider: String,
    /// Set for a cross-drive move/copy. Holds both drives, the files still to
    /// go and how far the job got, so a retry can pick up where it stopped.
    #[serde(default)]
    pub cross: Option<CrossRef>,
    /// Id of the folder task a hidden child belongs to.
    ///
    /// A folder download is one row in the list: the walker streams the files it
    /// finds into real download tasks, but those are bookkeeping — they are not
    /// announced, not listed and not persisted, so a 3000-file folder means one
    /// row and one progress number instead of 3000 of each.
    #[serde(default)]
    pub parent: Option<String>,
    /// Never leaves the backend; see `parent`.
    #[serde(default)]
    pub hidden: bool,
    /// A folder task whose walk has not finished yet. `size` keeps growing while
    /// this is true, so the list shows "正在读取" instead of a false percentage.
    #[serde(default)]
    pub listing: bool,
    /// Files found by the walk, finished, and failed — the folder task's own
    /// progress, shown as "12 / 340 个文件".
    #[serde(default)]
    pub children_total: u64,
    #[serde(default)]
    pub children_done: u64,
    #[serde(default)]
    pub children_failed: u64,
    /// How many times the transfer was restarted automatically after a network
    /// error (or after the app closed mid-transfer). Reset by a manual retry, so
    /// the counter never lies about what the user asked for.
    #[serde(default)]
    pub attempts: u32,
    /// When the automatic retry may start, as epoch milliseconds. Only set while
    /// `status == "queued"` and a retry is waiting out its backoff; the
    /// supervisor polls it once a second.
    #[serde(default)]
    pub retry_at: Option<i64>,
    /// Pinned jobs sort above their peers and start as soon as a slot frees.
    #[serde(default)]
    pub pinned: bool,
    /// Per-task speed cap in KiB/s. `None` follows the global setting; a value
    /// caps this transfer alone (whichever is lower wins).
    #[serde(default)]
    pub limit_kbps: Option<u32>,
    /// Root of the folder, so a retry can walk it again after a restart without
    /// keeping the whole file list.
    #[serde(default)]
    pub folder: Option<FolderRef>,
    /// Set on a folder *upload*: the local directory being pushed up and the
    /// remote folder it lands in. The children of such a task are hidden file
    /// uploads, exactly like a folder download's children are hidden downloads.
    #[serde(default)]
    pub upload_dir: Option<UploadDirRef>,
}

/// Root of a folder download.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderRef {
    /// Which drive the folder lives on (`"quark"`, `"pan115"`, …).
    pub provider: String,
    /// Native id on that drive.
    pub fid: String,
    pub name: String,
}

/// Root of a folder upload.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadDirRef {
    /// Which drive the files go to (`"quark"`, `"cloud189"`, …).
    pub provider: String,
    /// Native id of the remote folder the tree is created in.
    pub pdir_fid: String,
    /// Local directory on disk.
    pub path: String,
    pub name: String,
    /// `"rename"` / `"skip"` / `"overwrite"`, copied from the settings so a
    /// resume after a restart behaves like the original upload.
    #[serde(default)]
    pub conflict: String,
}

/// One file found by the folder walker.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FolderFile {
    /// Native id on the folder's drive.
    fid: String,
    name: String,
    /// Subfolder inside the download root (empty for the root itself).
    relative_dir: PathBuf,
    size: u64,
}

/// One cache the sidecar keeps of a listing that already happened.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct SubDir {
    fid: String,
    name: String,
}

/// What a folder's sidecar file holds.
///
/// `files` is every file discovered so far, `dirs` is the listings that already
/// completed (their files are in `files`, so resuming must not list them
/// again), and `complete` says the whole tree was walked.
struct Listing {
    files: Vec<FolderFile>,
    dirs: std::collections::HashMap<String, Vec<SubDir>>,
    complete: bool,
}

/// How many times a directory listing is retried before it is skipped.
const WALK_RETRIES: u32 = 3;

/// First backoff between two listing attempts; doubles each time.
const WALK_BACKOFF_MS: u64 = 1_500;

/// How many child downloads a folder task keeps alive at once.
///
/// The queue gates the real concurrency, so this is only about not creating a
/// hundred thousand tasks up front: a window also means a cancel is instant and
/// the memory stays flat no matter how big the folder is.
const FOLDER_WINDOW: usize = 24;
/// How often a folder task re-reads its children and announces its progress.
const FOLDER_TICK_MS: u64 = 400;

/// How many automatic restarts a transfer gets before it is left failed.
pub const MAX_AUTO_RETRIES: u32 = 10;

/// Backoff for attempt `n` (1-based): 5s, 15s, 45s, then 2 minutes.
pub fn retry_delay(attempt: u32) -> i64 {
    match attempt {
        0 | 1 => 5_000,
        2 => 15_000,
        3 => 45_000,
        _ => 120_000,
    }
}

/// Is this failure the kind a retry can fix? One classifier only — the engine
/// already asks `is_retryable` before spending another round on a file.
pub fn retryable(message: &str) -> bool {
    is_retryable(&AppError::new(message))
}

/// Kinds the supervisor can hand back to a worker without inventing a new row.
/// A single-file upload is *not* resumable: the drive has to be sent the file
/// again from the first byte, so it restarts as a fresh task instead.
fn resumable_kind(task: &TransferTask) -> bool {
    match task.kind.as_str() {
        "download" | "folder" | "cross" | "copy" | "move" => true,
        "upload" => task.upload_dir.is_some(),
        _ => false,
    }
}

/// Sort bucket for the transfer list: 0 = running, 1 = waiting (queued or
/// paused), 2 = finished. Mirrored by `STATUS_RANK` in TransfersView.vue.
fn status_rank(status: &str) -> u8 {
    match status {
        "running" | "hashing" => 0,
        "queued" | "paused" => 1,
        _ => 2,
    }
}
/// Depth limit for the walk; deeper trees almost always mean a symlink loop.
const FOLDER_MAX_DEPTH: usize = 32;

/// How many files of a folder *upload* may be in flight at once. Uploads are
/// bandwidth bound, so the point is only to keep the pipe full without parking
/// thousands of tasks behind the manager's slot counter.
const UPLOAD_WINDOW: usize = 6;
/// Most files one folder upload will take. A local tree this large is almost
/// always a mistake (a home directory, a mounted disk).
const UPLOAD_MAX_FILES: usize = 20000;

/// One file of a cross-drive job, already expanded out of its folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossFile {
    /// Native id on the source drive.
    pub fid: String,
    /// Name to give the file on the target drive.
    pub name: String,
    pub size: u64,
    /// Native id of the folder on the target drive that receives it.
    pub to_parent: String,
}

/// Everything a cross-drive job needs, persisted with the task.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossRef {
    pub from_provider: String,
    pub to_provider: String,
    pub to_pdir_fid: String,
    /// `true` keeps the source file, `false` deletes it once the copy landed.
    pub copy: bool,
    /// Files not finished yet; finished ones are dropped as the job advances.
    pub files: Vec<CrossFile>,
}

/// Parameters for starting a cross-drive move/copy.
#[derive(Debug, Clone)]
pub struct CrossJob {
    pub files: Vec<CrossFile>,
    pub to_pdir_fid: String,
    pub copy: bool,
    pub name: String,
}

impl TransferTask {
    fn emit(&self, app: &AppHandle) {
        // A hidden child of a folder task reports through its parent.
        if self.hidden {
            return;
        }
        let _ = app.emit(EVENT_TRANSFER, self.clone());
    }
}

pub struct TransferManager {
    tasks: RwLock<HashMap<String, TransferTask>>,
    cancels: Mutex<HashMap<String, CancellationToken>>,
    /// Which run currently owns a folder task. A resumed folder gets a new
    /// generation, and the previous supervisor stops as soon as it sees that it
    /// is no longer the current one — otherwise two loops would download the
    /// same files and count every byte twice.
    folder_runs: Mutex<HashMap<String, u64>>,
    counter: AtomicU64,
    /// Worker slots in use, per drive. Counted per drive on purpose: the limits
    /// exist to stay under *one vendor's* throttling, so a queue of downloads
    /// from drive A must not hold back drive B.
    active_downloads: std::sync::Mutex<HashMap<String, usize>>,
    active_uploads: std::sync::Mutex<HashMap<String, usize>>,
    /// Simultaneous downloads (`settings.concurrent_transfers`).
    limit_downloads: AtomicU64,
    /// Simultaneous uploads (`settings.concurrent_uploads`).
    limit_uploads: AtomicU64,
    /// Wakes queued transfers when a slot frees up or the limit changes.
    notify: Notify,
    /// Where finished tasks are remembered between launches.
    store: Option<PathBuf>,
}

/// Upper bound on tasks written to `transfers.json`. Bounds the file at a few
/// hundred KiB while still keeping a whole large queue alive across restarts.
const PERSIST_LIMIT: usize = 4000;

/// How often a running queue is written to disk.
///
/// Only terminal states used to be persisted, so a running download could be
/// missing from `transfers.json` entirely when the app was killed — on restart
/// there was nothing to resume and the file was fetched again from zero. A few
/// seconds of loss is fine; losing the whole task is not.
const PERSIST_INTERVAL_MS: i64 = 3000;

/// Throttle for the write above: true when it is time to persist again.
fn persist_due() -> bool {
    static LAST: AtomicI64 = AtomicI64::new(0);
    let now = now_millis();
    let last = LAST.load(Ordering::Relaxed);
    if now - last < PERSIST_INTERVAL_MS {
        return false;
    }
    LAST.store(now, Ordering::Relaxed);
    true
}

/// Process-wide download cap in bytes per second (0 = unlimited).
///
/// A single number for all downloads: the point of the setting is to stop the
/// app from eating the whole link. Uploads have their own cap, because a slow
/// uplink is usually the reason to set one at all.
static SPEED_LIMIT: AtomicU64 = AtomicU64::new(0);

/// Upload cap in bytes per second (0 = unlimited).
static UPLOAD_SPEED_LIMIT: AtomicU64 = AtomicU64::new(0);

/// Sets the download cap. `kbps` is KiB/s, matching what the settings UI shows.
pub fn set_speed_limit(kbps: u64) {
    SPEED_LIMIT.store(kbps.saturating_mul(1024), Ordering::Relaxed);
}

/// Sets the upload cap (KiB/s).
pub fn set_upload_speed_limit(kbps: u64) {
    UPLOAD_SPEED_LIMIT.store(kbps.saturating_mul(1024), Ordering::Relaxed);
}

/// The current upload cap in bytes per second (0 = unlimited).
pub(crate) fn upload_speed_limit_bytes() -> u64 {
    UPLOAD_SPEED_LIMIT.load(Ordering::Relaxed)
}

/// The current cap in bytes per second (0 = unlimited).
///
/// Read by the segmented engine's limiter, which cannot reuse [`throttle`]: that
/// one measures a single writer against the whole budget, so several workers
/// calling it each get the full budget and the cap stops holding.
pub(crate) fn speed_limit_bytes() -> u64 {
    SPEED_LIMIT.load(Ordering::Relaxed)
}

/// Sleeps just enough to keep `written` bytes on schedule.
///
/// Called after each chunk: the budget is the bytes so far over the cap, and the
/// deficit against the elapsed time is how long the writer has to wait. Granular
/// (per chunk) rather than a token bucket, which is plenty for a desktop client.
pub(crate) async fn throttle(started: Instant, written: u64) {
    let cap = SPEED_LIMIT.load(Ordering::Relaxed);
    if cap == 0 || written == 0 {
        return;
    }
    let budget = Duration::from_secs_f64(written as f64 / cap as f64);
    let elapsed = started.elapsed();
    if budget > elapsed {
        tokio::time::sleep(budget - elapsed).await;
    }
}

/// Releases a worker slot when the task body finishes (including early returns).
struct SlotGuard {
    manager: Arc<TransferManager>,
    upload: bool,
    provider: String,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let counter = if self.upload {
            &self.manager.active_uploads
        } else {
            &self.manager.active_downloads
        };
        if let Ok(mut active) = counter.lock() {
            let left = active.get(&self.provider).copied().unwrap_or(0);
            if left <= 1 {
                active.remove(&self.provider);
            } else {
                active.insert(self.provider.clone(), left - 1);
            }
        }
        self.manager.notify.notify_waiters();
    }
}

/// What one drive may use at once (`settings.driveLimits`). Zero means "use the
/// app-wide default", so an untouched drive keeps following the global value.
#[derive(Debug, Clone, Copy, Default)]
pub struct DriveLimit {
    /// Slot counts; 0 follows the app-wide default.
    pub downloads: u64,
    pub uploads: u64,
    /// Speed caps in KiB/s. `None` follows the global one, `Some(0)` means this
    /// drive is explicitly unlimited.
    pub download_cap: Option<u64>,
    pub upload_cap: Option<u64>,
}

static DRIVE_LIMITS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, DriveLimit>>> =
    std::sync::OnceLock::new();

fn drive_limits() -> &'static std::sync::Mutex<HashMap<String, DriveLimit>> {
    DRIVE_LIMITS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Installs the per-drive overrides. Called from `update_settings`; queued jobs
/// wake up because the slot waiters are notified afterwards.
pub fn set_drive_limits(limits: HashMap<String, DriveLimit>) {
    match drive_limits().lock() {
        Ok(mut slot) => *slot = limits,
        Err(poisoned) => *poisoned.into_inner() = limits,
    }
}

pub fn drive_limit(provider: &str) -> DriveLimit {
    match drive_limits().lock() {
        Ok(slot) => slot.get(provider).copied().unwrap_or_default(),
        Err(poisoned) => poisoned
            .into_inner()
            .get(provider)
            .copied()
            .unwrap_or_default(),
    }
}

/// Slot count for one drive: its own override, else `fallback`.
fn drive_slots(provider: &str, upload: bool, fallback: u64) -> u64 {
    let own = drive_limit(provider);
    let value = if upload { own.uploads } else { own.downloads };
    if value == 0 { fallback } else { value }
}

/// Speed cap for one drive in bytes/s, if it overrides the global one.
pub fn drive_cap(provider: &str, upload: bool) -> Option<u64> {
    let own = drive_limit(provider);
    let kbps = if upload { own.upload_cap } else { own.download_cap };
    kbps.map(|kbps| kbps * 1024)
}

/// Per-task cap: the individual limit wins, then the drive's, then the global.
fn task_cap(task: &TransferTask, upload: bool) -> Option<u64> {
    task.limit_kbps
        .map(|kbps| u64::from(kbps) * 1024)
        .or_else(|| drive_cap(&task.provider, upload))
}

/// Parameters for starting a download task.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadJob {
    /// Qualified id (`"<provider>:<native>"`).
    pub fid: String,
    pub name: String,
    pub size: u64,
    pub dir: String,
    /// Set when the file lives in a share rather than the user's own drive.
    pub share: Option<ShareRef>,
    /// Which drive serves the file; persisted so a retry after a restart can
    /// rebuild the context.
    #[serde(default)]
    pub provider: String,
    /// Set when this file is one entry of a folder download. The task is then
    /// created hidden and never gets a row of its own.
    #[serde(default)]
    pub parent: Option<String>,
}

/// Everything needed to fetch a single file out of a share.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareRef {
    /// Which drive hosts the share (`"quark"`, `"yun139"`, …). Persisted so a
    /// retry after a restart can rebuild the right provider.
    #[serde(default)]
    pub provider: String,
    pub pwd_id: String,
    pub stoken: String,
    /// Drive-specific addressing token for this entry (Quark's
    /// `share_fid_token`, 123's etag/s3 key, Baidu's empty string).
    #[serde(default)]
    pub fid_token: String,
    /// Extract code, needed by the drives that re-authenticate per request
    /// (139) or per download (Baidu).
    #[serde(default)]
    pub passcode: String,
}

/// Where a download's bytes come from.
pub enum DownloadCtx {
    /// Any drive that implements the provider trait.
    Provider(Arc<dyn DriveProvider>),
    /// A file inside someone's share. The provider mints the url and the
    /// headers; the engine still owns resume, retry and progress. The share
    /// itself travels on the task (`TransferTask::share`) so a retry after a
    /// restart can rebuild this without the original payload.
    Share(Arc<dyn DriveProvider>),
}

/// Parameters for starting an upload task.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadJob {
    pub path: String,
    pub pdir_fid: String,
    pub name: Option<String>,
    /// Set when this file is one entry of a folder upload: the task is created
    /// hidden, so the list keeps a single row for the whole folder.
    #[serde(default)]
    pub parent: Option<String>,
}

impl TransferManager {
    pub fn new(downloads: u32, uploads: u32, store: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            tasks: RwLock::new(HashMap::new()),
            cancels: Mutex::new(HashMap::new()),
            folder_runs: Mutex::new(HashMap::new()),
            counter: AtomicU64::new(0),
            active_downloads: std::sync::Mutex::new(HashMap::new()),
            active_uploads: std::sync::Mutex::new(HashMap::new()),
            limit_downloads: AtomicU64::new(normalize_limit(downloads)),
            limit_uploads: AtomicU64::new(normalize_limit(uploads)),
            notify: Notify::new(),
            store,
        })
    }

    /// Loads the task list written by the previous session.
    ///
    /// Unfinished work is restored as **paused**, not discarded: the partial
    /// file is still on disk, so the record has to come back for the user to
    /// resume it. (Previously only finished tasks survived, which is why an
    /// interrupted download vanished from the list while its `.part` stayed
    /// behind on disk.)
    /// Called when the supervisor could not restart a queued task: parks it for
    /// another backoff, or marks it failed once the attempts are used up.
    pub async fn defer_retry(&self, id: &str, app: &AppHandle, message: &str) -> String {
        let now = now_millis();
        let too_many = std::sync::atomic::AtomicBool::new(false);
        let delay = std::sync::atomic::AtomicI64::new(0);
        let text = message.to_string();
        self.patch(id, app, |t| {
            t.attempts += 1;
            if t.attempts > MAX_AUTO_RETRIES {
                too_many.store(true, std::sync::atomic::Ordering::Relaxed);
                t.status = "failed".into();
                t.retry_at = None;
                t.error = Some(format!("自动重试 {} 次仍未成功：{text}", MAX_AUTO_RETRIES));
                return;
            }
            let wait = retry_delay(t.attempts);
            delay.store(wait, std::sync::atomic::Ordering::Relaxed);
            t.status = "queued".into();
            t.retry_at = Some(now + wait);
            t.error = Some(text.clone());
        })
        .await;
        if too_many.load(std::sync::atomic::Ordering::Relaxed) {
            "已放弃".to_string()
        } else {
            format!("{} 秒后重试", delay.load(std::sync::atomic::Ordering::Relaxed) / 1000)
        }
    }

    /// Pins a job: it sorts above its peers and, if it is waiting, is handed the
    /// next free slot first.
    /// Caps this transfer alone. A running transfer picks the new cap up on its
    /// next attempt (or after pause/resume): the limiter is built once per
    /// attempt, and rebuilding it mid-flight would restart the file.
    pub async fn set_task_limit(
        &self,
        app: &AppHandle,
        id: &str,
        kbps: Option<u32>,
    ) -> AppResult<TransferTask> {
        let mut guard = self.tasks.write().await;
        let task = guard
            .get_mut(id)
            .ok_or_else(|| AppError::new("找不到该任务"))?;
        task.limit_kbps = kbps.filter(|kbps| *kbps > 0);
        task.updated_at = now_millis();
        let copy = task.clone();
        drop(guard);
        copy.emit(app);
        Ok(copy)
    }

    pub async fn set_pinned(
        self: &Arc<Self>,
        app: &AppHandle,
        id: &str,
        pinned: bool,
    ) -> AppResult<TransferTask> {
        let Some(task) = self.snapshot(id).await else {
            return Err(AppError::new("任务不存在"));
        };
        self.patch(id, app, |t| t.pinned = pinned).await;
        if pinned && task.status == "queued" {
            // Re-announce the slot so the pinned job is considered again.
            self.notify.notify_waiters();
        }
        self.snapshot(id)
            .await
            .ok_or_else(|| AppError::new("任务不存在"))
    }

    /// Tasks the supervisor should pick up right now: queued, not owned by a
    /// live worker (a queued task waiting for a slot already has its token) and
    /// past its retry deadline as well as ones that never had one — that is
    /// exactly the set `restore()` left behind and the set an auto-retry parked.
    pub async fn due_retries(&self) -> Vec<String> {
        let now = now_millis();
        let tasks = self.tasks.read().await;
        let cancels = self.cancels.lock().await;
        let mut due: Vec<String> = tasks
            .values()
            .filter(|t| t.status == "queued")
            .filter(|t| !cancels.contains_key(&t.id))
            .filter(|t| t.retry_at.is_none_or(|at| at <= now))
            .map(|t| t.id.clone())
            .collect();
        due.sort();
        due
    }

    pub async fn restore(self: &Arc<Self>, app: &AppHandle) {
        let Some(path) = self.store.clone() else {
            return;
        };
        let Ok(text) = tokio::fs::read_to_string(&path).await else {
            return;
        };
        let Ok(saved) = serde_json::from_str::<Vec<TransferTask>>(&text) else {
            return;
        };
        // `persist` writes the newest 100 with the newest first, so re-reverse to
        // chronological order and keep the *tail*: taking from the front used to
        // restore the oldest entries and drop the jobs the user just created.
        let mut restored = Vec::new();
        let skip = saved.len().saturating_sub(100);
        for mut task in saved.into_iter().rev().skip(skip) {
            if !matches!(task.status.as_str(), "done" | "failed" | "canceled") {
                // A job that was moving (or waiting its turn) when the app died
                // continues on start; only an explicit pause keeps it parked.
                // The supervisor picks it up within a second.
                task.status = if task.status == "paused" {
                    "paused".to_string()
                } else {
                    "queued".to_string()
                };
                task.error = None;
                task.speed = 0.0;
                task.attempts = 0;
                task.retry_at = None;
                task.listing = false;
                // Believe the partial's own accounting rather than the saved
                // counter, and not blindly its length: a segmented download
                // preallocates the file so the length lies, and the sidecar
                // plan is the truth. A small-file partial has no sidecar and
                // was written sequentially, so its length is the truth —
                // `partial_bytes` picks the right one, which keeps a finished
                // photo from flashing 0 % on startup before it is renamed.
                if let Some(part) = task.part_path.as_deref() {
                    let part = Path::new(part);
                    task.transferred = crate::engine::partial_bytes(part, task.size);
                }
            }
            restored.push(task);
        }
        let mut tasks = self.tasks.write().await;
        for task in restored {
            tasks.insert(task.id.clone(), task.clone());
            task.emit(app);
        }
        drop(tasks);

        // A folder task removed while the app was closed leaves its sidecar
        // behind; nothing can resume it now.
        if let Some(root) = self.manifest_root() {
            let Ok(mut entries) = tokio::fs::read_dir(&root).await else {
                return;
            };
            while let Ok(Some(entry)) = entries.next_entry().await {
                let name = entry.file_name().to_string_lossy().to_string();
                let id = name.trim_end_matches(".jsonl").to_string();
                if !self.tasks.read().await.contains_key(&id) {
                    let _ = tokio::fs::remove_file(entry.path()).await;
                }
            }
        }
    }

    /// Writes the task list to disk (best effort, history + resumable jobs).
    async fn persist(&self) {
        let Some(path) = self.store.clone() else {
            return;
        };
        let snapshot: Vec<TransferTask> = {
            let tasks = self.tasks.read().await;
            let mut all: Vec<TransferTask> = tasks
                .values()
                .filter(|task| !task.hidden)
                .cloned()
                .collect();
            all.sort_by_key(|t| std::cmp::Reverse(t.created_at));
            // Unfinished work must survive a restart: its `.part` file is on
            // disk and the record is the only way back to it. Truncating the
            // whole list at 100 used to silently drop 2899 of a 3000-file folder
            // download. History keeps the most recent handful instead.
            let (unfinished, finished): (Vec<TransferTask>, Vec<TransferTask>) = all
                .into_iter()
                .partition(|t| !matches!(t.status.as_str(), "done" | "failed" | "canceled"));
            let mut keep = unfinished;
            keep.extend(finished.into_iter().take(100));
            keep.truncate(PERSIST_LIMIT);
            keep
        };
        if let Ok(text) = serde_json::to_string(&snapshot) {
            // Write through a temp file so a crash mid-write cannot leave a
            // truncated JSON that would silently drop the whole list.
            let tmp = path.with_extension("tmp");
            if tokio::fs::write(&tmp, text).await.is_ok() {
                let _ = tokio::fs::rename(&tmp, &path).await;
            }
        }
    }

    /// Persists on a short debounce instead of on every progress tick: the file
    /// now also carries running jobs, and a 400ms ticker would hammer the disk.
    ///
    /// `tauri::async_runtime::spawn`, not `tokio::spawn`: this is called from
    /// `setup()`, which runs on the main thread before the Tokio reactor is
    /// entered, and `tokio::spawn` there panics with "there is no reactor
    /// running".
    pub fn start_persister(self: &Arc<Self>) {
        if self.store.is_none() {
            return;
        }
        let manager = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                manager.persist().await;
            }
        });
    }

    /// Applies a new download concurrency limit; queued tasks pick it up.
    pub fn set_limit(&self, concurrent: u32) {
        self.limit_downloads
            .store(normalize_limit(concurrent), Ordering::Relaxed);
        self.notify.notify_waiters();
    }

    /// Applies a new upload concurrency limit.
    pub fn set_upload_limit(&self, concurrent: u32) {
        self.limit_uploads
            .store(normalize_limit(concurrent), Ordering::Relaxed);
        self.notify.notify_waiters();
    }

    /// Waits until a worker slot is free. Returns `None` when cancelled while queued.
    async fn acquire(self: &Arc<Self>, token: &CancellationToken, provider: &str) -> Option<SlotGuard> {
        self.acquire_priority(token, false, false, provider).await
    }

    /// `priority` is the "置顶" case: a pinned job may take one slot beyond the
    /// configured limit, which is exactly what makes it jump the queue instead
    /// of merely being listed first.
    async fn acquire_priority(
        self: &Arc<Self>,
        token: &CancellationToken,
        priority: bool,
        upload: bool,
        provider: &str,
    ) -> Option<SlotGuard> {
        loop {
            if token.is_cancelled() {
                return None;
            }
            {
                let (counter, configured) = if upload {
                    (&self.active_uploads, &self.limit_uploads)
                } else {
                    (&self.active_downloads, &self.limit_downloads)
                };
                let limit = drive_slots(provider, upload, configured.load(Ordering::Relaxed));
                let mut active = match counter.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                let running = active.get(provider).copied().unwrap_or(0) as u64;
                let ceiling = if priority { limit + 1 } else { limit };
                if running < ceiling {
                    active.insert(provider.to_string(), running as usize + 1);
                    return Some(SlotGuard {
                        manager: Arc::clone(self),
                        upload,
                        provider: provider.to_string(),
                    });
                }
            }
            tokio::select! {
                biased;
                _ = token.cancelled() => return None,
                _ = self.notify.notified() => {}
                // A fallback only: the notify above is what actually frees a
                // waiter. Polling every 250ms meant a 3000-file folder woke
                // every parked task 12000 times a second.
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    }

    pub async fn list(&self) -> Vec<TransferTask> {
        let tasks = self.tasks.read().await;
        let mut all: Vec<TransferTask> = tasks
            .values()
            .filter(|task| !task.hidden)
            .cloned()
            .collect();
        // What is moving comes first, then what waits, then what is over; inside
        // a group the newest task wins. Kept in step with the UI's own sort so a
        // reload does not reshuffle the rows.
        all.sort_by_key(|t| {
            (
                status_rank(&t.status),
                !t.pinned,
                std::cmp::Reverse(t.created_at),
            )
        });
        all
    }


    async fn next_id(&self) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        format!("{}-{}", now_millis(), n)
    }

    async fn insert(&self, task: TransferTask) -> TransferTask {
        self.tasks
            .write()
            .await
            .insert(task.id.clone(), task.clone());
        // A task that only exists in memory does not survive a crash: write the
        // queue out as soon as one appears (throttled, so a folder's children
        // do not each cost a disk write).
        if persist_due() {
            self.persist().await;
        }
        task
    }

    async fn patch<F>(&self, id: &str, app: &AppHandle, f: F)
    where
        F: FnOnce(&mut TransferTask),
    {
        let updated = {
            let mut tasks = self.tasks.write().await;
            match tasks.get_mut(id) {
                Some(task) => {
                    f(task);
                    task.updated_at = now_millis();
                    Some(task.clone())
                }
                None => None,
            }
        };
        if let Some(task) = updated {
            let terminal = matches!(
                task.status.as_str(),
                "done" | "failed" | "canceled" | "paused"
            );
            task.emit(app);
            if terminal || persist_due() {
                self.persist().await;
            }
        }
    }

    /// Removes a task.
    ///
    /// `purge_local` also deletes the files it produced: for a finished
    /// download that is the file (or, for a folder, the tree) on disk, and for
    /// an unfinished one its `.part` placeholder, which would otherwise linger
    /// forever with nothing pointing at it.
    pub async fn remove(
        &self,
        id: &str,
        app: &AppHandle,
        providers: Option<&crate::providers::Providers>,
        purge_local: bool,
    ) -> AppResult<()> {
        // Cancel the parent *and* every child worker before dropping the
        // records. Each file child has its own cancellation token, so without
        // this a child keeps writing its `.part` — or even finishes a file —
        // after the folder row is gone, and the deleted files "come back".
        let child_ids = self.child_ids(id).await;
        let mut stopped = self.cancel(id).await;
        for cid in &child_ids {
            if self.cancel(cid).await {
                stopped = true;
            }
        }
        if stopped {
            // Give the workers a beat to observe cancellation and close their
            // file handles before the partial files are unlinked.
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        // Take the parent and all its children in one lock so nothing can be
        // re-added between the two removals.
        let (parent, children) = {
            let mut tasks = self.tasks.write().await;
            let parent = tasks.remove(id);
            let mut children = Vec::new();
            for cid in &child_ids {
                if let Some(task) = tasks.remove(cid) {
                    children.push(task);
                }
            }
            (parent, children)
        };
        let Some(parent) = parent else {
            return Ok(());
        };
        if purge_local {
            // `local_path` is the folder's root on disk (the user's chosen
            // download dir for a folder download). Never `remove_dir_all` that —
            // only delete the files this task produced, then prune the empty
            // subdirectories, stopping at the root.
            purge_local_tree(&parent, &children).await;
            // Uploads leave finished files on the drive: drop those too (only
            // the ones this task actually uploaded — skipped pre-existing files
            // never got a task record, so they are safe).
            purge_remote(providers, &parent, &children).await;
        } else {
            discard_partial(&parent).await;
            for child in &children {
                discard_partial(child).await;
            }
        }
        self.drop_manifest(id).await;
        let _ = app.emit(EVENT_REMOVED, id.to_string());
        self.persist().await;
        Ok(())
    }

    pub async fn clear_finished(&self, app: &AppHandle) -> AppResult<()> {
        let removed: Vec<TransferTask> = {
            let mut tasks = self.tasks.write().await;
            let keep = |t: &TransferTask| {
                t.hidden || !matches!(t.status.as_str(), "done" | "failed" | "canceled")
            };
            let removed: Vec<TransferTask> = tasks
                .values()
                .filter(|t| !keep(t))
                .cloned()
                .collect();
            tasks.retain(|_, t| keep(t));
            removed
        };
        for task in removed {
            discard_partial(&task).await;
            let _ = app.emit(EVENT_REMOVED, task.id);
        }
        self.persist().await;
        Ok(())
    }

    /// Pauses many tasks at once, returning the ones that changed.
    ///
    /// The caller announces the whole batch with one event: pausing a 3000-file
    /// queue used to send 3000 updates, each re-rendering the list.
    pub async fn pause_many(&self, ids: &[String]) -> Vec<TransferTask> {
        for id in ids {
            self.cancel(id).await;
        }
        let changed = {
            let mut tasks = self.tasks.write().await;
            let mut changed = Vec::new();
            for id in ids {
                if let Some(task) = tasks.get_mut(id) {
                    if matches!(task.status.as_str(), "queued" | "running" | "hashing") {
                        task.status = "paused".to_string();
                        task.error = None;
                        task.speed = 0.0;
                        task.updated_at = now_millis();
                        changed.push(task.clone());
                    }
                }
            }
            changed
        };
        if !changed.is_empty() {
            self.persist().await;
        }
        changed
    }

    /// Cancels many tasks at once, returning the ones that changed.
    pub async fn cancel_many(&self, ids: &[String]) -> Vec<TransferTask> {
        for id in ids {
            self.cancel(id).await;
        }
        let changed = {
            let mut tasks = self.tasks.write().await;
            let mut changed = Vec::new();
            for id in ids {
                if let Some(task) = tasks.get_mut(id) {
                    if matches!(task.status.as_str(), "queued" | "running" | "hashing") {
                        task.status = "canceled".to_string();
                        task.speed = 0.0;
                        task.updated_at = now_millis();
                        changed.push(task.clone());
                    }
                }
            }
            changed
        };
        if !changed.is_empty() {
            self.persist().await;
        }
        changed
    }

    /// Drops many task records (and their partial files), returning the ids that
    /// actually existed.
    pub async fn remove_many(
        &self,
        ids: &[String],
        providers: Option<&crate::providers::Providers>,
        purge_local: bool,
    ) -> Vec<String> {
        // Cancel every parent *and* its children up front (each child has its
        // own token), so a folder's in-flight workers can't finish a file after
        // the row is gone.
        let mut child_ids: Vec<String> = Vec::new();
        for id in ids {
            child_ids.extend(self.child_ids(id).await);
        }
        let mut stopped = false;
        for id in ids {
            if self.cancel(id).await {
                stopped = true;
            }
        }
        for cid in &child_ids {
            if self.cancel(cid).await {
                stopped = true;
            }
        }
        // One beat for the whole batch, not one per task, or removing a
        // thousand running downloads would take two minutes.
        if stopped {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        // Take parents and children in one lock, grouped per parent.
        let mut parents: Vec<TransferTask> = Vec::new();
        let mut removed_ids: Vec<String> = Vec::new();
        let mut orphans: Vec<TransferTask> = Vec::new();
        {
            let mut tasks = self.tasks.write().await;
            for id in ids {
                if let Some(task) = tasks.remove(id) {
                    removed_ids.push(id.clone());
                    parents.push(task);
                }
            }
            for cid in &child_ids {
                if let Some(task) = tasks.remove(cid) {
                    orphans.push(task);
                }
            }
        }
        // Group children by their parent id so each parent's purge sees its own.
        let mut by_parent: std::collections::HashMap<String, Vec<TransferTask>> =
            std::collections::HashMap::new();
        for child in orphans {
            if let Some(pid) = &child.parent {
                by_parent.entry(pid.clone()).or_default().push(child);
            }
        }
        for parent in &parents {
            let children = by_parent.remove(&parent.id).unwrap_or_default();
            if purge_local {
                purge_local_tree(parent, &children).await;
                purge_remote(providers, parent, &children).await;
            } else {
                discard_partial(parent).await;
                for child in &children {
                    discard_partial(child).await;
                }
            }
            self.drop_manifest(&parent.id).await;
        }
        if !removed_ids.is_empty() {
            self.persist().await;
        }
        removed_ids
    }

    /// Live files of a folder task, for the expanded row in the transfer list.
    pub async fn children(&self, parent: &str) -> Vec<TransferTask> {
        let tasks = self.tasks.read().await;
        let mut list: Vec<TransferTask> = tasks
            .values()
            .filter(|t| t.parent.as_deref() == Some(parent))
            .cloned()
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    /// Cancels a running worker. Returns whether one was actually running.
    async fn cancel(&self, id: &str) -> bool {
        match self.cancels.lock().await.remove(id) {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    /// Stops a transfer while keeping everything needed to continue it later.
    pub async fn pause_task(&self, id: &str, app: &AppHandle) -> AppResult<()> {
        self.cancel(id).await;
        self.patch(id, app, |task| {
            if matches!(task.status.as_str(), "queued" | "running" | "hashing") {
                task.status = "paused".to_string();
                task.error = None;
                task.speed = 0.0;
            }
        })
        .await;
        self.persist().await;
        Ok(())
    }

    pub async fn cancel_task(&self, id: &str, app: &AppHandle) -> AppResult<()> {
        self.cancel(id).await;
        self.patch(id, app, |task| {
            if matches!(task.status.as_str(), "queued" | "running" | "hashing") {
                task.status = "canceled".to_string();
                task.speed = 0.0;
            }
        })
        .await;
        Ok(())
    }

    pub async fn start_download(
        self: &Arc<Self>,
        app: AppHandle,
        ctx: DownloadCtx,
        job: DownloadJob,
    ) -> AppResult<TransferTask> {
        self.start_download_task(app, ctx, job, true).await
    }

    /// Starts a download without sending its own event.
    ///
    /// A folder download expands into one task per file; announcing each of them
    /// separately is what flooded the renderer. The caller collects the tasks
    /// and sends a single [`EVENT_TRANSFERS`] instead.
    pub async fn start_download_quiet(
        self: &Arc<Self>,
        app: AppHandle,
        ctx: DownloadCtx,
        job: DownloadJob,
    ) -> AppResult<TransferTask> {
        self.start_download_task(app, ctx, job, false).await
    }

    async fn start_download_task(
        self: &Arc<Self>,
        app: AppHandle,
        ctx: DownloadCtx,
        job: DownloadJob,
        announce: bool,
    ) -> AppResult<TransferTask> {
        let id = self.next_id().await;
        let target_dir = PathBuf::from(&job.dir);
        tokio::fs::create_dir_all(&target_dir).await?;
        // A leftover `.part` from an earlier attempt (same directory, same
        // name) means the file is half fetched: keep that name so the Range
        // resume lines up instead of writing a second copy next to it.
        let natural = target_dir.join(&job.name);
        let mut final_path = unique_path(&natural);
        let mut part_path = with_suffix(&final_path, ".part");
        let resume_path = with_suffix(&natural, ".part");
        // A `.part` on disk *is* the file we were downloading, so it wins even
        // when a finished file of the same name exists (a retry that clashed
        // with an older copy). Starting a fresh `"name (2).part"` next to it
        // threw away every byte the previous attempt had, which looked exactly
        // like "it is not resuming, it is downloading again".
        //
        // It also names the finished file: keeping the partial's own name is
        // what stops a resumed download from landing next to the copy it just
        // produced as "name (2)".
        let mut already_there = false;
        if resume_path.exists() {
            part_path = resume_path;
            final_path = natural.clone();
            // A partial next to a file of exactly the expected size means the
            // download finished and only the cleanup was lost (the app was
            // killed between the rename and the bookkeeping). Fetching it again
            // would write a second copy of the same file.
            already_there = job.size > 0 && file_complete(&natural, job.size).await;
        }
        // Bytes already on disk count immediately, otherwise the progress bar
        // jumps from 0 to a large number on the first tick. The part file is
        // pre-allocated by the segmented engine, so its length is the *whole*
        // file from the start; the sidecar plan is the only truth there. A
        // small-file partial has no sidecar and was written sequentially, so
        // its length is the truth — `partial_bytes` picks the right one.
        let start = crate::engine::partial_bytes(&part_path, job.size);
        // Resume decisions are invisible from the outside: a task that starts
        // over looks exactly like one that continues until the byte counter
        // moves. One line here answers "did it find the partial" for a bug
        // report without turning on any debug build.
        crate::ylog!(
            "download: {} | size={} | part={} exists={} | plan={} | final_exists={}",
            job.name,
            job.size,
            part_path.display(),
            part_path.exists(),
            start,
            natural.exists()
        );

        let task = TransferTask {
            id: id.clone(),
            kind: "download".to_string(),
            name: job.name.clone(),
            fid: Some(job.fid.clone()),
            local_path: final_path.to_string_lossy().to_string(),
            remote_dir_fid: None,
            size: job.size,
            transferred: start,
            speed: 0.0,
            status: "queued".to_string(),
            error: None,
            created_at: now_millis(),
            updated_at: now_millis(),
            rapid: false,
            prepared: 0,
            connections: 0,
            segments: 0,
            segments_done: 0,
            part_path: Some(part_path.to_string_lossy().to_string()),
            share: job.share.clone(),
            provider: job.provider.clone(),
            cross: None,
            // A child of a folder download is created hidden: it must never
            // reach the list, not even for the instant between `insert` and a
            // later `patch`.
            parent: job.parent.clone(),
            hidden: job.parent.is_some(),
            listing: false,
            children_total: 0,
            children_done: 0,
            children_failed: 0,
            attempts: 0,
            retry_at: None,
            pinned: false,
            limit_kbps: None,
            folder: None,
            upload_dir: None,
        };
        let task = self.insert(task).await;
        if announce {
            task.emit(&app);
        }

        if already_there {
            // Nothing left to fetch: drop the leftover partial and its plan and
            // report the task as finished.
            let _ = tokio::fs::remove_file(&part_path).await;
            crate::engine::discard_progress(&part_path);
            self.patch(&task.id, &app, |t| {
                t.status = "done".to_string();
                t.transferred = job.size;
                t.speed = 0.0;
                t.part_path = None;
            })
            .await;
            return Ok(self.snapshot(&task.id).await.unwrap_or(task));
        }

        self.spawn_download(
            app,
            ctx,
            task.clone(),
            job.fid,
            part_path,
            final_path,
        )
        .await;
        Ok(task)
    }

    /// Starts a folder download as **one** task.
    ///
    /// The walk streams files into hidden child downloads instead of turning the
    /// folder into thousands of rows: the list shows one entry with "12 / 340 个
    /// 文件", and a cancel or a pause is a single action on it. Nothing about the
    /// file list is kept — a resume walks the folder again and counts the files
    /// already on disk as done.
    pub async fn start_folder(
        self: &Arc<Self>,
        app: AppHandle,
        drive: Arc<dyn DriveProvider>,
        folder: FolderRef,
        dir: PathBuf,
    ) -> AppResult<TransferTask> {
        let provider = crate::providers::ProviderId::parse(&folder.provider)
            .ok_or_else(|| AppError::new(format!("未知的网盘：{}", folder.provider)))?;
        tokio::fs::create_dir_all(&dir).await?;
        let task = TransferTask {
            id: self.next_id().await,
            kind: "folder".to_string(),
            name: folder.name.clone(),
            fid: Some(crate::providers::qualify(provider, &folder.fid)),
            local_path: dir.to_string_lossy().to_string(),
            remote_dir_fid: None,
            size: 0,
            transferred: 0,
            speed: 0.0,
            status: "queued".to_string(),
            error: None,
            created_at: now_millis(),
            updated_at: now_millis(),
            rapid: false,
            prepared: 0,
            connections: 0,
            segments: 0,
            segments_done: 0,
            part_path: None,
            share: None,
            provider: folder.provider.clone(),
            cross: None,
            parent: None,
            hidden: false,
            listing: true,
            children_total: 0,
            children_done: 0,
            children_failed: 0,
            attempts: 0,
            retry_at: None,
            pinned: false,
            limit_kbps: None,
            folder: Some(folder),
            upload_dir: None,
        };
        let task = self.insert(task).await;
        task.emit(&app);
        self.spawn_folder(app, drive, task.clone()).await;
        Ok(task)
    }

    /// Restarts a folder task after a pause, a cancel or a restart.
    pub async fn resume_folder(
        self: &Arc<Self>,
        app: AppHandle,
        drive: Arc<dyn DriveProvider>,
        id: &str,
    ) -> AppResult<TransferTask> {
        let mut task = {
            let tasks = self.tasks.read().await;
            tasks
                .get(id)
                .cloned()
                .ok_or_else(|| AppError::new("任务不存在"))?
        };
        if task.kind != "folder" {
            return Err(AppError::new("该任务不是文件夹下载"));
        }
        if task.folder.is_none() {
            return Err(AppError::new("任务缺少文件夹信息"));
        }
        task.status = "queued".to_string();
        task.error = None;
        task.speed = 0.0;
        task.transferred = 0;
        task.listing = true;
        task.children_total = 0;
        task.children_done = 0;
        task.children_failed = 0;
        task.updated_at = now_millis();
        let task = self.insert(task).await;
        task.emit(&app);
        self.spawn_folder(app, drive, task.clone()).await;
        Ok(task)
    }

    /// Starts the supervisor loop for a folder task.
    ///
    /// The cancel token is registered *before* the loop is spawned. Registering
    /// it inside the spawned future left a window in which a pause arriving
    /// right after the start found no token, did nothing, and the folder kept
    /// downloading behind a paused row.
    async fn spawn_folder(
        self: &Arc<Self>,
        app: AppHandle,
        drive: Arc<dyn DriveProvider>,
        task: TransferTask,
    ) {
        let id = task.id.clone();
        let token = CancellationToken::new();
        let generation = {
            let mut runs = self.folder_runs.lock().await;
            let generation = runs.get(&id).copied().unwrap_or(0) + 1;
            runs.insert(id.clone(), generation);
            generation
        };
        {
            let mut cancels = self.cancels.lock().await;
            // Resuming while the old loop still breathes: stop it first, so the
            // two never run side by side.
            if let Some(old) = cancels.insert(id.clone(), token.clone()) {
                old.cancel();
            }
        }
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            manager
                .run_folder(app, drive, task, token, generation)
                .await;
            // Only the newest run may clean up; an older one finishing late
            // must not drop the token of the run that replaced it.
            let mut runs = manager.folder_runs.lock().await;
            if runs.get(&id).copied() == Some(generation) {
                runs.remove(&id);
                drop(runs);
                manager.cancels.lock().await.remove(&id);
            }
        });
    }

    /// True while `generation` is still the run that owns this folder.
    async fn folder_is_current(&self, id: &str, generation: u64) -> bool {
        self.folder_runs.lock().await.get(id).copied() == Some(generation)
    }

    /// Starts a folder upload: one row for the whole local directory, hidden
    /// children for the files inside it.
    pub async fn start_upload_folder(
        self: &Arc<Self>,
        app: AppHandle,
        drive: Arc<dyn DriveProvider>,
        dir: UploadDirRef,
    ) -> AppResult<TransferTask> {
        let provider = crate::providers::ProviderId::parse(&dir.provider)
            .ok_or_else(|| AppError::new(format!("未知的网盘：{}", dir.provider)))?;
        let root = PathBuf::from(&dir.path);
        if !root.is_dir() {
            return Err(AppError::new("文件夹不存在"));
        }
        let task = TransferTask {
            id: self.next_id().await,
            kind: "upload".to_string(),
            name: dir.name.clone(),
            fid: None,
            local_path: dir.path.clone(),
            remote_dir_fid: Some(crate::providers::qualify(provider, &dir.pdir_fid)),
            size: 0,
            transferred: 0,
            speed: 0.0,
            status: "queued".to_string(),
            error: None,
            created_at: now_millis(),
            updated_at: now_millis(),
            rapid: false,
            prepared: 0,
            connections: 0,
            segments: 0,
            segments_done: 0,
            part_path: None,
            share: None,
            provider: dir.provider.clone(),
            cross: None,
            parent: None,
            hidden: false,
            listing: true,
            children_total: 0,
            children_done: 0,
            children_failed: 0,
            attempts: 0,
            retry_at: None,
            pinned: false,
            limit_kbps: None,
            folder: None,
            upload_dir: Some(dir),
        };
        let task = self.insert(task).await;
        task.emit(&app);
        self.spawn_upload_folder(app, drive, task.clone(), false).await;
        Ok(task)
    }

    /// Restarts a folder upload after a pause, a cancel or a restart. Files
    /// already on the drive with the same name and size are skipped, so the
    /// second attempt only sends what is missing.
    pub async fn resume_upload_folder(
        self: &Arc<Self>,
        app: AppHandle,
        drive: Arc<dyn DriveProvider>,
        id: &str,
    ) -> AppResult<TransferTask> {
        let mut task = {
            let tasks = self.tasks.read().await;
            tasks
                .get(id)
                .cloned()
                .ok_or_else(|| AppError::new("任务不存在"))?
        };
        if task.kind != "upload" || task.upload_dir.is_none() {
            return Err(AppError::new("该任务不是文件夹上传"));
        }
        task.status = "queued".to_string();
        task.error = None;
        task.speed = 0.0;
        task.transferred = 0;
        task.listing = true;
        task.children_done = 0;
        task.children_failed = 0;
        task.updated_at = now_millis();
        let task = self.insert(task).await;
        task.emit(&app);
        self.spawn_upload_folder(app, drive, task.clone(), true).await;
        Ok(task)
    }

    /// Starts the supervisor loop for a folder upload (same generation guard as
    /// a folder download, so a resume never leaves two loops behind).
    async fn spawn_upload_folder(
        self: &Arc<Self>,
        app: AppHandle,
        drive: Arc<dyn DriveProvider>,
        task: TransferTask,
        resumed: bool,
    ) {
        let id = task.id.clone();
        let token = CancellationToken::new();
        let generation = {
            let mut runs = self.folder_runs.lock().await;
            let generation = runs.get(&id).copied().unwrap_or(0) + 1;
            runs.insert(id.clone(), generation);
            generation
        };
        {
            let mut cancels = self.cancels.lock().await;
            if let Some(old) = cancels.insert(id.clone(), token.clone()) {
                old.cancel();
            }
        }
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            manager
                .run_upload_folder(app, drive, task, token, generation, resumed)
                .await;
            let mut runs = manager.folder_runs.lock().await;
            if runs.get(&id).copied() == Some(generation) {
                runs.remove(&id);
                drop(runs);
                manager.cancels.lock().await.remove(&id);
            }
        });
    }

    pub async fn snapshot(&self, id: &str) -> Option<TransferTask> {
        self.tasks.read().await.get(id).cloned()
    }

    /// Pushes a local directory up as one task: it walks the tree, creates the
    /// remote folders and keeps `UPLOAD_WINDOW` file uploads in flight.
    async fn run_upload_folder(
        self: &Arc<Self>,
        app: AppHandle,
        drive: Arc<dyn DriveProvider>,
        parent: TransferTask,
        token: CancellationToken,
        generation: u64,
        resumed: bool,
    ) {
        let id = parent.id.clone();
        let Some(dir) = parent.upload_dir.clone() else {
            return;
        };
        let Some(provider) = crate::providers::ProviderId::parse(&dir.provider) else {
            return;
        };
        let root = PathBuf::from(&dir.path);
        self.patch(&id, &app, |t| {
            t.status = "running".to_string();
            t.listing = true;
            t.error = None;
        })
        .await;

        if resumed {
            // The files that were in flight when the previous run stopped may
            // still be committing on the drive. Listing too early made the
            // uploader believe the name was free and send a second copy — the
            // drive then stored it as `name(timestamp).ext`. A short settle
            // costs nothing next to the transfer itself.
            tokio::time::sleep(Duration::from_millis(2500)).await;
            if token.is_cancelled() || !self.folder_is_current(&id, generation).await {
                return;
            }
        }
        let mut files = match scan_local(&root).await {
            Ok(files) => files,
            Err(err) => {
                finish_failed(self, &app, &id, err.to_string(), false).await;
                return;
            }
        };
        if files.is_empty() {
            finish_failed(self, &app, &id, "文件夹里没有可上传的文件".to_string(), false).await;
            return;
        }
        files.sort_by(|a, b| a.relative.cmp(&b.relative));
        let total_bytes: u64 = files.iter().map(|f| f.size).sum();
        let total_files = files.len() as u64;
        self.patch(&id, &app, |t| {
            t.size = total_bytes;
            t.children_total = total_files;
            t.listing = false;
        })
        .await;

        let mut queue: std::collections::VecDeque<LocalFile> = files.into();
        let mut dirs = RemoteDirs::default();
        // Files the drive already holds: on a resume these are skipped without
        // sending a byte, and they count as finished right away.
        let mut skip_ahead: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut live: Vec<(String, String, u64)> = Vec::new();
        let mut stored: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        let mut done_files: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut failed_files: std::collections::HashSet<String> = std::collections::HashSet::new();
        // Keeps the first few names so the folder's error can say *which* files
        // the drive refused, not just how many.
        let mut failed_names: Vec<String> = Vec::new();
        let mut skipped_files: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut first_error: Option<String> = None;
        let mut last_bytes = 0u64;
        let mut last_at = Instant::now();
        // Smoothed folder speed: bytes arrive in bursts, so a pure per-tick
        // delta reads 0 on the ticks between bursts and the row blinks between
        // a number and a dash. Average over a few ticks and hold the last real
        // rate through the gaps, the same way the per-file ticker does.
        let mut speed_samples: std::collections::VecDeque<u64> =
            std::collections::VecDeque::new();
        const SPEED_WINDOW: usize = 3;
        let mut speed_hold = SpeedHold::new();
        const SPEED_HOLD: Duration = Duration::from_millis(2500);
        let mut skipped = 0u64;

        loop {
            if !self.folder_is_current(&id, generation).await {
                let ids: Vec<String> = live.iter().map(|(cid, _, _)| cid.clone()).collect();
                self.drop_children(&ids, "canceled").await;
                return;
            }
            if token.is_cancelled() {
                let ids: Vec<String> = live.iter().map(|(cid, _, _)| cid.clone()).collect();
                self.drop_children(&ids, "canceled").await;
                self.patch(&id, &app, |t| {
                    t.listing = false;
                    t.speed = 0.0;
                })
                .await;
                return;
            }

            while live.len() < UPLOAD_WINDOW {
                let Some(file) = queue.pop_front() else {
                    break;
                };
                let key = file_key(file.relative.parent().unwrap_or(Path::new("")), &file.name);
                let prepared =
                    prepare_upload(&drive, &dir, &file, &mut dirs, &mut skip_ahead).await;
                let (parent_fid, name) = match prepared {
                    Ok(None) => {
                        skipped += 1;
                        stored.insert(key.clone(), file.size);
                        done_files.insert(key);
                        continue;
                    }
                    Ok(Some(pair)) => pair,
                    Err(err) => {
                        failed_files.insert(key);
                        if first_error.is_none() {
                            first_error = Some(err.to_string());
                        }
                        continue;
                    }
                };
                let job = UploadJob {
                    path: file.absolute.to_string_lossy().to_string(),
                    pdir_fid: crate::providers::qualify(provider, &parent_fid),
                    name: Some(name),
                    parent: Some(id.clone()),
                };
                match self
                    .start_upload(app.clone(), DownloadCtx::Provider(Arc::clone(&drive)), job)
                    .await
                {
                    Ok(child) => {
                        // `start_upload` builds a child with `hidden` already
                        // set (the job carries the parent), so the row never
                        // appears in the list even briefly.
                        live.push((child.id.clone(), key, file.size));
                    }
                    Err(err) => {
                        crate::ylog!("{} 上传失败：{err}", file.name);
                        if failed_files.insert(key.clone()) && failed_names.len() < 8 {
                            failed_names.push(key);
                        }
                        if first_error.is_none() {
                            first_error = Some(err.to_string());
                        }
                    }
                }
            }

            // Harvest the children that reached a terminal state.
            let mut still: Vec<(String, String, u64)> = Vec::new();
            for (cid, key, size) in std::mem::take(&mut live) {
                let Some(child) = self.snapshot(&cid).await else {
                    continue;
                };
                match child.status.as_str() {
                    "done" => {
                        done_files.insert(key.clone());
                        stored.insert(key, size.max(child.transferred).min(size));
                    }
                    "failed" | "canceled" => {
                        let unsupported = child
                            .error
                            .as_deref()
                            .map(is_unsupported_upload)
                            .unwrap_or(false);
                        if unsupported {
                            skipped_files.insert(key.clone());
                        } else {
                            crate::ylog!(
                                "{} 上传失败：{}",
                                key,
                                child.error.clone().unwrap_or_else(|| "未知原因".to_string())
                            );
                            if failed_files.insert(key.clone()) && failed_names.len() < 8 {
                                failed_names.push(key.clone());
                            }
                        }
                        stored.insert(key, child.transferred.min(size));
                        if first_error.is_none() && !unsupported {
                            first_error = child.error.clone();
                        }
                    }
                    _ => still.push((cid, key, size)),
                }
            }
            live = still;

            if queue.is_empty() && live.is_empty() {
                break;
            }

            let mut bytes: u64 = stored.values().sum();
            for (cid, _, _) in &live {
                if let Some(child) = self.snapshot(cid).await {
                    bytes += child.transferred;
                }
            }
            let now = Instant::now();
            let elapsed = now.duration_since(last_at).as_secs_f64();
            let instant_speed = if elapsed > 0.05 {
                bytes.saturating_sub(last_bytes) as f64 / elapsed
            } else {
                0.0
            };
            if elapsed > 0.05 {
                last_bytes = bytes;
                last_at = now;
            }
            speed_samples.push_back((instant_speed * elapsed) as u64);
            while speed_samples.len() > SPEED_WINDOW {
                speed_samples.pop_front();
            }
            let window_secs = elapsed * speed_samples.len() as f64;
            let averaged = if window_secs > 0.05 {
                speed_samples.iter().sum::<u64>() as f64 / window_secs
            } else {
                0.0
            };
            // Hold the last real rate through a burst gap so the readout does
            // not blink between a number and a dash every 400 ms.
            let speed = speed_hold.apply(averaged, now, SPEED_HOLD);
            let (done_count, failed_count) = (done_files.len() as u64, failed_files.len() as u64);
            let error_now = first_error.clone();
            self.patch(&id, &app, move |t| {
                t.transferred = bytes.min(total_bytes);
                t.speed = speed;
                t.children_done = done_count;
                t.children_failed = failed_count;
                t.error = error_now;
            })
            .await;
            tokio::time::sleep(Duration::from_millis(FOLDER_TICK_MS)).await;
        }

        let ok = done_files.len() as u64 + skipped_files.len() as u64;
        let bad = failed_files.len() as u64;
        let skipped = skipped + skipped_files.len() as u64;
        self.patch(&id, &app, move |t| {
            t.listing = false;
            t.speed = 0.0;
            // The loop breaks as soon as the last child lands, so the counters
            // from the previous tick are one file short: the final numbers are
            // written here rather than by an aggregate pass that never runs.
            t.children_done = ok;
            t.children_total = t.children_total.max(ok + bad);
            t.transferred = t.size;
            let reason = first_error
                .clone()
                .unwrap_or_else(|| "未知原因".to_string());
            // Name the files: "install.sh、setup.bat 等 3 个文件" tells the user
            // it was the drive's file-type rule, not a flaky network.
            let names = {
                let mut shown: Vec<String> = failed_names
                    .iter()
                    .map(|key| {
                        key.rsplit('/')
                            .next()
                            .unwrap_or(key.as_str())
                            .to_string()
                    })
                    .collect();
                shown.truncate(3);
                if bad as usize > shown.len() {
                    format!("{} 等 {bad} 个文件", shown.join("、"))
                } else {
                    shown.join("、")
                }
            };
            if bad == 0 {
                t.status = "done".to_string();
                t.children_failed = 0;
                t.error = None;
            } else if ok > 0 {
                // Most of the folder made it: mark it finished and keep the
                // count + reason as a note instead of painting the whole row red.
                t.status = "done".to_string();
                t.error = Some(format!(
                    "{names} 上传失败（成功 {ok} 个，跳过 {skipped} 个）：{reason}，可以点继续重试这些文件"
                ));
            } else {
                t.status = "failed".to_string();
                t.error = Some(format!("{names} 上传失败：{reason}"));
            }
        })
        .await;
        // One popup for the whole folder, on success or failure: the child
        // uploads stay silent (they carry a `parent`), so a 400-file folder no
        // longer fires a notification per file.
        if !token.is_cancelled() {
            if failed_files.is_empty() {
                crate::tray::notify(
                    &app,
                    "上传完成",
                    &format!("{} 共 {ok} 个文件已上传", parent.name),
                );
            } else {
                crate::tray::notify(
                    &app,
                    "上传结束，有文件失败",
                    &format!("{}：成功 {ok} 个，失败 {bad} 个", parent.name),
                );
            }
        }
    }

    /// Walks the folder, hands each file to a child download, and reports the
    /// aggregate on the parent row.
    async fn run_folder(
        self: &Arc<Self>,
        app: AppHandle,
        drive: Arc<dyn DriveProvider>,
        parent: TransferTask,
        token: CancellationToken,
        generation: u64,
    ) {
        let id = parent.id.clone();
        let folder_name = parent.name.clone();
        let Some(folder) = parent.folder.clone() else {
            return;
        };
        let Some(provider) = crate::providers::ProviderId::parse(&folder.provider) else {
            return;
        };
        let root = PathBuf::from(&parent.local_path);
        self.patch(&id, &app, |t| {
            t.status = "running".to_string();
            t.listing = true;
            t.error = None;
        })
        .await;

        // A resumed folder starts from a clean slate: children left over from
        // the previous run (failed ones the user may have already retried,
        // whatever) would otherwise pile up in the expanded list.
        {
            let mut tasks = self.tasks.write().await;
            let stale: Vec<String> = tasks
                .values()
                .filter(|t| t.parent.as_deref() == Some(id.as_str()))
                .map(|t| t.id.clone())
                .collect();
            for cid in stale {
                tasks.remove(&cid);
            }
        }

        let (tx, walk_rx) = tokio::sync::mpsc::channel::<FolderFile>(512);
        // The sidecar remembers every file found so far *and* every listing that
        // already completed. Resuming therefore neither re-lists the whole tree
        // (which is what hammered the drive's API into "too many requests") nor
        // re-downloads anything: cached files are replayed, cached directories
        // are walked from memory.
        let manifest = self.manifest_path(&id);
        let listing = match &manifest {
            Some(path) => read_listing(path).await,
            None => None,
        };
        let complete = listing.as_ref().is_some_and(|l| l.complete);
        let (replayed, cache) = match listing {
            Some(l) => (l.files, l.dirs),
            None => (Vec::new(), std::collections::HashMap::new()),
        };
        // Keys of everything already accounted for, so a file cannot be added
        // twice — not by a replay overlapping the walk, and not by a double
        // listing on the drive's side.
        let mut seen: std::collections::HashSet<String> = replayed
            .iter()
            .map(|file| file_key(&file.relative_dir, &file.name))
            .collect();
        let mut total = replayed.len() as u64;
        let mut bytes_found: u64 = replayed.iter().map(|file| file.size).sum();
        {
            let source = token.clone();
            let walker = Arc::clone(&drive);
            let start = folder.fid.clone();
            let storing = manifest.clone();
            tokio::spawn(async move {
                for file in replayed {
                    if source.is_cancelled() || tx.send(file).await.is_err() {
                        return;
                    }
                }
                if complete {
                    return;
                }
                walk_folder(walker, start, PathBuf::new(), tx, source, cache, storing).await;
            });
        }

        // Pre-warm stage: resolve each file's download link *before* it lands in
        // the dispatcher, so a freed download slot spends its time moving bytes
        // instead of waiting on a url mint. It is a transparent passthrough —
        // files arrive in the same order — with a bounded buffer sized to the
        // download concurrency: up to that many files have their link ready and
        // waiting when a slot opens. Warm is best-effort: a failed mint just
        // falls through to the real download, which mints again.
        //
        // Warming is *concurrent* (via `buffered`, which keeps output order) so
        // a slow mint for one file does not block warming the next — the same
        // per-fid singleflight that 0.4.15 added makes parallel mints for
        // different files safe while coalescing any race for the same file.
        //
        // Only 阿里云盘 reports `supports_warm_download()` (its url cache lives
        // 120 s). Every other drive skips this whole stage, so its path stays
        // byte-for-byte what it was before — no extra per-file stat, no extra
        // task, no changed ordering.
        let mut rx: tokio::sync::mpsc::Receiver<FolderFile> = if drive.supports_warm_download() {
            let warm_capacity = {
                let cfg = self.limit_downloads.load(Ordering::Relaxed) as usize;
                cfg.clamp(1, FOLDER_WINDOW)
            };
            let warm_concurrency = warm_capacity.clamp(1, 8);
            let (warm_tx, warm_rx) = tokio::sync::mpsc::channel::<FolderFile>(warm_capacity);
            {
                use futures_util::StreamExt;
                let warmer = Arc::clone(&drive);
                let stop = token.clone();
                let base = root.clone();
                tokio::spawn(async move {
                    let mut stream = tokio_stream::wrappers::ReceiverStream::new(walk_rx)
                        .map(|file| {
                            let d = Arc::clone(&warmer);
                            let base = base.clone();
                            async move {
                                // Skip files already on disk: on a resume the
                                // dispatcher drops these without downloading,
                                // so minting a link for them would be thousands
                                // of wasted API calls — exactly the 429 pattern
                                // this pipeline is meant to avoid.
                                let path = if file.relative_dir.as_os_str().is_empty() {
                                    base.join(&file.name)
                                } else {
                                    crate::paths::safe_join(&base, &file.relative_dir)
                                        .join(&file.name)
                                };
                                if !file_complete(&path, file.size).await {
                                    // Swallowed on purpose: the dispatcher's
                                    // own `open_download` is the source of
                                    // truth. A warm failure must never stop a
                                    // download.
                                    let _ = d.warm_download(&file.fid).await;
                                }
                                file
                            }
                        })
                        .buffered(warm_concurrency);
                    while let Some(file) = stream.next().await {
                        if stop.is_cancelled() {
                            return;
                        }
                        if warm_tx.send(file).await.is_err() {
                            return;
                        }
                    }
                });
            }
            warm_rx
        } else {
            walk_rx
        };

        // Bytes are kept per file and never decrease. A file that was half
        // downloaded, paused and then resumed used to be counted once for the
        // half and again for the whole, which is why "已下载" jumped after every
        // pause; keying by file makes the number monotonic.
        let mut stored: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        let mut done_files: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut failed_files: std::collections::HashSet<String> = std::collections::HashSet::new();
        // (child id, file key): the key is what ties a child back to its file.
        // Files that still have a `.part` next to them: "continue" has to
        // continue one of these, not race ahead to whatever the walk offers
        // next. Walk files that are not in this set wait in `held` until every
        // unfinished file has been picked up again.
        let mut resuming = pending_partials(&root).await;
        crate::ylog!(
            "folder: {} | cached={} | partials={}",
            folder_name,
            total,
            resuming.len()
        );
        let mut front: std::collections::VecDeque<FolderFile> = std::collections::VecDeque::new();
        let mut held: std::collections::VecDeque<FolderFile> = std::collections::VecDeque::new();
        let mut live: Vec<(String, String)> = Vec::new();
        // Children that failed and were *kept* rather than deleted: the expanded
        // list shows their name and error, and "重试" resumes that same row. A
        // retried one moves back into `live` and starts counting again.
        let mut failed_children: Vec<(String, String)> = Vec::new();
        let mut walking = true;
        let mut made_dirs: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        let mut bytes_total = 0u64;
        let (mut done, mut failed) = (0u64, 0u64);
        let mut first_error: Option<String> = None;
        // Hold the folder's summed speed through the gaps between child-file
        // switches: a child finishing drops its speed to 0 at once, and the
        // next one starts at 0 for a tick, so the sum blinks to a dash even
        // though bytes are still flowing overall.
        let mut speed_hold = SpeedHold::new();
        const FOLDER_SPEED_HOLD: Duration = Duration::from_millis(2500);

        loop {
            if resuming.is_empty() && !held.is_empty() {
                front.append(&mut held);
            }
            if !walking && live.is_empty() && front.is_empty() {
                // Files parked behind the partial queue would otherwise be
                // dropped when the walk never reports the file that owns a
                // leftover `.part` (renamed on the drive, or a stale partial
                // from another folder). Release them instead of finishing the
                // folder with half its files never started.
                if !held.is_empty() {
                    resuming.clear();
                    front.append(&mut held);
                    continue;
                }
                break;
            }
            if !self.folder_is_current(&id, generation).await {
                // A newer run took the folder over. Hand its children back and
                // leave the row alone: the new loop is the one reporting now.
                let ids: Vec<String> = live.iter().map(|(cid, _)| cid.clone()).collect();
                self.drop_children(&ids, "canceled").await;
                return;
            }
            // Files parked while the partials drained still have to start after
            // the walk is over, so the queue — not the walk — is what keeps
            // dispatching possible.
            //
            // The dispatch window follows the user's download concurrency in a
            // strict 1:2 ratio: with N simultaneous downloads, up to 2N files
            // are live (N downloading + N queued, their links already warmed),
            // so a freed slot always has its next file ready without the queue
            // growing past what the setting implies.
            let configured = self.limit_downloads.load(Ordering::Relaxed) as usize;
            let live_cap = (drive_slots(&folder.provider, false, configured as u64) as usize * 2)
                .clamp(1, FOLDER_WINDOW);
            let can_take = live.len() < live_cap && (walking || !front.is_empty());
            tokio::select! {
                biased;
                _ = token.cancelled() => {
                    let ids: Vec<String> = live.iter().map(|(cid, _)| cid.clone()).collect();
                self.drop_children(&ids, "canceled").await;
                    // The command that cancelled us already set the status; only
                    // the folder-specific fields are ours to clear.
                    self.patch(&id, &app, |t| {
                        t.listing = false;
                        t.speed = 0.0;
                    })
                    .await;
                    return;
                }
                file = async {
                    if let Some(file) = front.pop_front() {
                        return Some(file);
                    }
                    rx.recv().await
                }, if can_take => match file {
                    Some(file) => {
                        if seen.insert(file_key(&file.relative_dir, &file.name)) {
                            total += 1;
                            bytes_found += file.size;
                            if let Some(path) = &manifest {
                                append_manifest(path, &file).await;
                            }
                        }
                        let dir = if file.relative_dir.as_os_str().is_empty() {
                            root.clone()
                        } else {
                            crate::paths::safe_join(&root, &file.relative_dir)
                        };
                        let key = file_key(&file.relative_dir, &file.name);
                        // A finished file is free: it costs no slot and no
                        // network, so count it toward progress *before* the
                        // partial-queue parking below. Previously the complete
                        // check ran after the `held` branch, which meant every
                        // already-downloaded photo was parked while the run
                        // drained its `.part` files — the bar sat at 0 until
                        // then, which looked like the resume had failed.
                        if file_complete(&dir.join(&file.name), file.size).await {
                            stored.insert(key.clone(), file.size);
                            done_files.insert(key);
                            continue;
                        }
                        if !resuming.is_empty() && !resuming.contains(&key) {
                            // Not one of the unfinished ones and not complete:
                            // park it, the walk resumes once the queue of
                            // partials is drained.
                            held.push_back(file);
                            continue;
                        }
                        if made_dirs.insert(dir.clone())
                            && tokio::fs::create_dir_all(&dir).await.is_err()
                        {
                            failed_files.insert(key);
                        } else {
                            let job = DownloadJob {
                                fid: crate::providers::qualify(provider, &file.fid),
                                name: file.name.clone(),
                                size: file.size,
                                dir: dir.to_string_lossy().to_string(),
                                share: None,
                                provider: folder.provider.clone(),
                                parent: Some(id.clone()),
                            };
                            match self
                                .start_download_quiet(
                                    app.clone(),
                                    DownloadCtx::Provider(Arc::clone(&drive)),
                                    job,
                                )
                                .await
                            {
                                Ok(child) => {
                                    // Created hidden by `start_download_task`
                                    // (the job carries the parent), so nothing
                                    // ever reaches the list.
                                    live.push((child.id.clone(), key));
                                }
                                Err(err) => {
                                    failed_files.insert(key);
                                    first_error.get_or_insert_with(|| err.to_string());
                                }
                            }
                        }
                    }
                    None => {
                        walking = false;
                        if let Some(path) = &manifest {
                            append_manifest_end(path).await;
                        }
                    }
                },
                _ = tokio::time::sleep(Duration::from_millis(FOLDER_TICK_MS)) => {}
            }

            // Reap the children that reached a terminal state.
            let states = {
                let tasks = self.tasks.read().await;
                live.iter()
                    .filter_map(|(cid, key)| {
                        tasks.get(cid).map(|t| {
                            (
                                cid.clone(),
                                key.clone(),
                                t.status.clone(),
                                t.transferred,
                                t.size,
                                t.error.clone(),
                            )
                        })
                    })
                    .collect::<Vec<_>>()
            };
            for (cid, key, status, transferred, size, error) in states {
                match status.as_str() {
                    "done" => {
                        resuming.remove(&key);
                        stored.insert(key.clone(), size.max(transferred));
                        done_files.insert(key.clone());
                        failed_files.remove(&key);
                    }
                    // A cancelled or failed attempt keeps the bytes it did
                    // write: the file is retried later, but those bytes are
                    // already on disk and must not be added twice.
                    "failed" | "canceled" => {
                        resuming.remove(&key);
                        let known = stored.get(&key).copied().unwrap_or(0);
                        stored.insert(key.clone(), known.max(transferred));
                        if status == "failed" {
                            failed_files.insert(key.clone());
                            if let Some(err) = error.filter(|e| !e.is_empty()) {
                                first_error.get_or_insert(err);
                            }
                            // Keep the row: the user needs to see which file it
                            // was and why, and retry that one file.
                            failed_children.push((cid.clone(), key.clone()));
                            live.retain(|(x, _)| x != &cid);
                            continue;
                        }
                        // A skipped file is gone on purpose.
                    }
                    _ => continue,
                }
                self.tasks.write().await.remove(&cid);
                live.retain(|(x, _)| x != &cid);
            }

            // A failed file the user retried comes back to life on the same row:
            // pick it up, drop it from the failure count and let `live` reap it.
            if !failed_children.is_empty() {
                let snapshot = {
                    let tasks = self.tasks.read().await;
                    failed_children
                        .iter()
                        .map(|(cid, key)| {
                            tasks.get(cid).map(|t| {
                                (
                                    cid.clone(),
                                    key.clone(),
                                    t.status.clone(),
                                    t.transferred,
                                    t.size,
                                )
                            })
                        })
                        .collect::<Vec<_>>()
                };
                let mut still: Vec<(String, String)> = Vec::new();
                let mut finished: Vec<String> = Vec::new();
                for row in snapshot {
                    let Some((cid, key, status, transferred, size)) = row else {
                        // Removed by the user: forget it.
                        continue;
                    };
                    match status.as_str() {
                        "queued" | "running" | "hashing" => {
                            failed_files.remove(&key);
                            live.push((cid, key));
                        }
                        "done" => {
                            failed_files.remove(&key);
                            stored.insert(key.clone(), size.max(transferred));
                            done_files.insert(key);
                            finished.push(cid);
                        }
                        _ => still.push((cid, key)),
                    }
                }
                failed_children = still;
                if !finished.is_empty() {
                    let mut tasks = self.tasks.write().await;
                    for cid in finished {
                        tasks.remove(&cid);
                    }
                }
            }

            // Announce the folder's own numbers, not its children's. A child
            // that resumes a half-done file only adds the difference between
            // what it has now and what was already counted.
            let (live_speed, live_pairs) = {
                let tasks = self.tasks.read().await;
                let mut speed = 0.0;
                let mut pairs = Vec::new();
                for (cid, key) in &live {
                    if let Some(t) = tasks.get(cid) {
                        speed += t.speed;
                        pairs.push((key.clone(), t.transferred));
                    }
                }
                (speed, pairs)
            };
            let folder_speed = speed_hold.apply(live_speed, Instant::now(), FOLDER_SPEED_HOLD);
            let transferred = folder_bytes(&stored, &live_pairs);
            bytes_total = transferred;
            let size = bytes_found.max(transferred);
            done = done_files.len() as u64;
            failed = failed_files.len() as u64;
            // True while the tree is still being walked (file count / total
            // size not final yet). It clears the moment the walk ends, so the
            // row shows a "统计中" hint while counting and nothing once the
            // totals are known — even if downloads are still running.
            let listing = walking;
            self.patch(&id, &app, move |t| {
                t.transferred = transferred;
                t.size = size;
                t.speed = folder_speed;
                t.listing = listing;
                t.children_total = total;
                t.children_done = done;
                t.children_failed = failed;
            })
            .await;
            if !can_take {
                tokio::time::sleep(Duration::from_millis(FOLDER_TICK_MS)).await;
            }
        }

        let message = if total == 0 {
            Some("文件夹中没有可下载的文件".to_string())
        } else if failed > 0 {
            Some(match first_error {
                Some(err) if !err.is_empty() => format!("{failed} 个文件失败：{err}"),
                _ => format!("{failed} 个文件下载失败"),
            })
        } else {
            None
        };
        let ok = message.is_none();
        if ok {
            self.drop_manifest(&id).await;
        }
        self.patch(&id, &app, move |t| {
            t.status = if ok { "done".to_string() } else { "failed".to_string() };
            t.listing = false;
            t.speed = 0.0;
            t.error = message;
            t.children_total = total;
            t.children_done = done;
            t.children_failed = failed;
            t.transferred = bytes_total;
            t.size = bytes_found.max(bytes_total);
        })
        .await;
        // Same rule as folder uploads: the files underneath stay silent, the
        // folder reports once.
        if total > 0 {
            crate::tray::notify(
                &app,
                if ok { "下载完成" } else { "下载结束，有文件失败" },
                &format!("{}：{done} / {total} 个文件", folder_name),
            );
        }
    }

    /// Sidecar listing of a folder task's files, next to `transfers.json`.
    ///
    /// The parent task itself stays one row no matter how big the folder is, so
    /// the file list has to live somewhere for a resume to skip the walk: the
    /// listing is written as it is discovered and ends with an `end` marker.
    fn manifest_path(&self, id: &str) -> Option<PathBuf> {
        Some(self.manifest_root()?.join(format!("{id}.jsonl")))
    }

    fn manifest_root(&self) -> Option<PathBuf> {
        Some(self.store.as_ref()?.parent()?.join("folders"))
    }

    /// Drops the sidecar of a folder task (done, cancelled for good, removed).
    async fn drop_manifest(&self, id: &str) {
        if let Some(path) = self.manifest_path(id) {
            let _ = tokio::fs::remove_file(path).await;
        }
    }

    /// Ids of the hidden children of a folder task, without removing them.
    /// Used to cancel every in-flight worker before the records are dropped —
    /// otherwise a child keeps writing its `.part` (or finishes a file) after
    /// the parent was removed, and the files "come back" after deletion.
    async fn child_ids(&self, parent: &str) -> Vec<String> {
        self.tasks
            .read()
            .await
            .values()
            .filter(|t| t.parent.as_deref() == Some(parent))
            .map(|t| t.id.clone())
            .collect()
    }

    /// Stops and drops the children of a folder task.
    async fn drop_children(&self, live: &[String], status: &str) {
        for cid in live {
            self.cancel(cid).await;
        }
        let mut tasks = self.tasks.write().await;
        for cid in live {
            if let Some(task) = tasks.get_mut(cid) {
                task.status = status.to_string();
                task.speed = 0.0;
            }
            tasks.remove(cid);
        }
    }

    /// Respawns a download for an existing task record, reusing its paths so a
    /// failed download continues from where it stopped.
    pub async fn retry_download(
        self: &Arc<Self>,
        app: AppHandle,
        ctx: DownloadCtx,
        id: &str,
    ) -> AppResult<TransferTask> {
        let task = {
            let tasks = self.tasks.read().await;
            tasks
                .get(id)
                .cloned()
                .ok_or_else(|| AppError::new("任务不存在"))?
        };
        if task.kind != "download" {
            return Err(AppError::new("该任务不是下载任务"));
        }
        let final_path = PathBuf::from(&task.local_path);
        let part_path = task
            .part_path
            .clone()
            .map(PathBuf::from)
            .unwrap_or_else(|| with_suffix(&final_path, ".part"));
        let part_for_patch = part_path.to_string_lossy().to_string();
        // How much is really on disk. The `.part` file is pre-allocated by the
        // segmented engine to the whole size from the first byte, so its length
        // lies there — but a small-file partial has no sidecar and its length
        // is the truth. `partial_bytes` picks whichever applies.
        let start = crate::engine::partial_bytes(&part_path, task.size);
        let fid = task.fid.clone().unwrap_or_default();
        self.patch(id, &app, move |t| {
            t.status = "queued".to_string();
            t.error = None;
            t.speed = 0.0;
            t.transferred = start;
            t.part_path = Some(part_for_patch);
        })
        .await;
        self.spawn_download(app, ctx, task.clone(), fid, part_path, final_path)
            .await;
        Ok(task)
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_download(
        self: &Arc<Self>,
        app: AppHandle,
        ctx: DownloadCtx,
        task: TransferTask,
        fid: String,
        part_path: PathBuf,
        final_path: PathBuf,
    ) {
        let id = task.id.clone();
        let size = task.size;
        // A child of a folder download stays silent: its parent row reports the
        // outcome once, and a per-file notification for a thousand-file folder
        // buried the desktop in popups.
        let announce = task.parent.is_none();
        let pinned = task.pinned;
        let token = CancellationToken::new();
        self.cancels.lock().await.insert(id.clone(), token.clone());

        let provider = task.provider.clone();
        let manager = Arc::clone(self);
        let handle = app.clone();
        tokio::spawn(async move {
            let Some(_slot) = manager
                .acquire_priority(&token, pinned, false, &provider)
                .await
            else {
                manager.cancels.lock().await.remove(&id);
                return;
            };
            manager
                .patch(&id, &handle, |t| {
                    if t.status == "queued" {
                        t.status = "running".to_string();
                    }
                })
                .await;

            let done = Arc::new(AtomicU64::new(0));
            // Bumped before every attempt so the speed readout rebases on the
            // bytes actually pulled by that attempt.
            let epoch = Arc::new(AtomicU64::new(0));
            let stats = Arc::new(crate::engine::Stats::default());
            let ticker = spawn_ticker(
                handle.clone(),
                manager.clone(),
                id.clone(),
                done.clone(),
                size,
                epoch.clone(),
                None,
                Some(Arc::clone(&stats)),
            );

            // A dropped connection or a stalled CDN endpoint is normal on a long
            // transfer; retry a few times, resuming from the `.part` each time,
            // instead of surfacing the first hiccup as a failure. Only the
            // attempt that finally gives up marks the task as failed, and it
            // keeps the partial file so the user can continue manually.
            const MAX_ATTEMPTS: u32 = 4;
            let mut result = Err(AppError::new("下载未开始"));
            for attempt in 1..=MAX_ATTEMPTS {
                if token.is_cancelled() {
                    result = Err(AppError::new("已取消"));
                    break;
                }
                if attempt > 1 {
                    // Let the CDN breathe, and report the retry so a stalled
                    // transfer does not look frozen.
                    let wait = Duration::from_secs(u64::from(attempt - 1) * 3);
                    manager
                        .patch(&id, &handle, |t| {
                            t.error = Some(format!("连接中断，正在重试（第 {attempt} 次）"));
                            t.speed = 0.0;
                        })
                        .await;
                    tokio::select! {
                        biased;
                        _ = token.cancelled() => break,
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
                epoch.fetch_add(1, Ordering::Relaxed);
                let attempt_result = match (&ctx, &task.share) {
                    (DownloadCtx::Share(drive), Some(share)) => {
                        run_share_download(
                            drive,
                            share,
                            &fid,
                            &part_path,
                            &final_path,
                            size,
                            done.clone(),
                            token.clone(),
                            Some(Arc::clone(&stats)),
                            task_cap(&task, false),
                        )
                        .await
                    }
                    (DownloadCtx::Provider(drive), _) => {
                        run_provider_download(
                            drive,
                            &fid,
                            &part_path,
                            &final_path,
                            size,
                            done.clone(),
                            token.clone(),
                            0,
                            Some(Arc::clone(&stats)),
                            task_cap(&task, false),
                        )
                        .await
                    }
                    (DownloadCtx::Share(_), None) => Err(AppError::new("分享下载缺少文件信息")),
                };
                match attempt_result {
                    Ok(()) => {
                        result = Ok(());
                        break;
                    }
                    Err(err) => {
                        if token.is_cancelled() || !is_retryable(&err) {
                            result = Err(err);
                            break;
                        }
                        result = Err(err);
                    }
                }
            }

            ticker.abort();
            manager.cancels.lock().await.remove(&id);

            match result {
                Ok(()) => {
                    // A pause that landed while the last chunk was in flight
                    // has already set "paused"; finishing the bytes must not
                    // flip the row to done behind the user's back.
                    if token.is_cancelled() {
                        manager
                            .patch(&id, &handle, |t| {
                                t.speed = 0.0;
                            })
                            .await;
                        return;
                    }
                    manager
                        .patch(&id, &handle, |t| {
                            t.status = "done".to_string();
                            t.transferred = t.size;
                            t.speed = 0.0;
                            // Retries leave a "正在重试" note behind; a
                            // finished task must not keep showing an error.
                            t.error = None;
                        })
                        .await;
                    if announce {
                        crate::tray::notify(
                            &handle,
                            "下载完成",
                            &format!("{} 已保存", task.name),
                        );
                    }
                }
                Err(err) => {
                    let canceled = token.is_cancelled();
                    let msg = err.to_string();
                    let shown = msg.clone();
                    let name = task.name.clone();
                    manager
                        .patch(&id, &handle, move |t| {
                            // A pause/cancel already set the final status; do not
                            // turn a paused job into a failed one.
                            if t.status == "paused" || t.status == "canceled" {
                                t.speed = 0.0;
                                return;
                            }
                            t.status = if canceled { "canceled".into() } else { "failed".into() };
                            // The `.part` is deliberately kept: `retry_download`
                            // resumes from it and `remove` deletes it.
                            t.error = if canceled { None } else { Some(msg) };
                            t.speed = 0.0;
                        })
                        .await;
                    if !canceled && announce {
                        crate::tray::notify(
                            &handle,
                            "下载失败",
                            &format!("{name}：{shown}"),
                        );
                    }
                }
            }
        });
    }

    pub async fn start_upload(
        self: &Arc<Self>,
        app: AppHandle,
        ctx: DownloadCtx,
        job: UploadJob,
    ) -> AppResult<TransferTask> {
        let path = PathBuf::from(&job.path);
        let meta = tokio::fs::metadata(&path).await?;
        if !meta.is_file() {
            return Err(AppError::new("只能上传文件"));
        }
        let file_name = job
            .name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .or_else(|| {
                path.file_name()
                    .and_then(|v| v.to_str())
                    .map(|v| v.to_string())
            })
            .ok_or_else(|| AppError::new("无效的文件名"))?;
        let DownloadCtx::Provider(drive) = ctx else {
            return Err(AppError::new("上传需要一个具体网盘"));
        };

        let id = self.next_id().await;
        let task = TransferTask {
            id: id.clone(),
            kind: "upload".to_string(),
            name: file_name.clone(),
            fid: None,
            local_path: path.to_string_lossy().to_string(),
            remote_dir_fid: Some(job.pdir_fid.clone()),
            size: meta.len(),
            transferred: 0,
            speed: 0.0,
            status: "queued".to_string(),
            error: None,
            created_at: now_millis(),
            updated_at: now_millis(),
            rapid: false,
            prepared: 0,
            connections: 0,
            segments: 0,
            segments_done: 0,
            part_path: None,
            share: None,
            provider: drive.id().as_str().to_string(),
            cross: None,
            parent: job.parent.clone(),
            hidden: job.parent.is_some(),
            listing: false,
            children_total: 0,
            children_done: 0,
            children_failed: 0,
            attempts: 0,
            retry_at: None,
            pinned: false,
            limit_kbps: None,
            folder: None,
            upload_dir: None,
        };
        let task = self.insert(task).await;
        if job.parent.is_none() {
            task.emit(&app);
        }
        let pinned = task.pinned;
        // Read once: a cap changed while the file is going up applies on the
        // next run, which matches what the row shows afterwards.
        let cap = task_cap(&task, true);

        let token = CancellationToken::new();
        self.cancels.lock().await.insert(id.clone(), token.clone());

        let provider = task.provider.clone();
        let manager = Arc::clone(self);
        let handle = app.clone();
        tokio::spawn(async move {
            let Some(_slot) = manager
                .acquire_priority(&token, pinned, true, &provider)
                .await
            else {
                manager.cancels.lock().await.remove(&id);
                return;
            };
            manager
                .patch(&id, &handle, |t| {
                    if t.status == "queued" {
                        t.status = "hashing".to_string();
                    }
                })
                .await;

            let done = Arc::new(AtomicU64::new(0));
            let sink = Arc::new(crate::providers::CounterSink::new(done.clone()));
            let ticker = spawn_ticker(
                handle.clone(),
                manager.clone(),
                id.clone(),
                done.clone(),
                meta.len(),
                Arc::new(AtomicU64::new(0)),
                Some(sink.prepared_counter()),
                None,
            );

            let sink_trait: Arc<dyn UploadSink> = Arc::new(ThrottledSink {
                inner: sink.clone(),
                started: Instant::now(),
                cap,
                provider: provider.clone(),
            });
            // Providers report `"uploading"` once the local file is prepared and
            // bytes start moving. Without this the task stayed on `"hashing"`
            // for the whole transfer, so the list said 校验中 while the file was
            // already going up. The phase itself is left alone: `rapid` below
            // still needs to tell a 秒传 from a real upload.
            let phase_watch = {
                let manager = Arc::clone(&manager);
                let handle = handle.clone();
                let id = id.clone();
                let sink = sink.clone();
                tokio::spawn(async move {
                    // `CounterSink` starts out on "uploading", so wait until the
                    // provider really entered the preparation phase first —
                    // otherwise a provider that is slow to open the file would
                    // be flipped to "running" before it hashed anything.
                    let mut hashing = false;
                    loop {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        match sink.current_phase().as_str() {
                            "hashing" => hashing = true,
                            "uploading" if hashing => {
                                manager
                                    .patch(&id, &handle, |t| {
                                        if t.status == "hashing" {
                                            t.status = "running".to_string();
                                        }
                                    })
                                    .await;
                                return;
                            }
                            _ => {}
                        }
                    }
                })
            };
            let native_parent = crate::providers::native_of(&job.pdir_fid);
        // Silent for children of a folder upload — the folder row announces the
        // result once instead of one popup per file.
        let announce = job.parent.is_none();
            // Racing the provider future against the cancel token is what makes
            // "暂停/取消" mean something for uploads: quark (and others) ignore
            // the token inside `upload()`, so a 50 MB request used to run to
            // completion and then still be reported as finished after cancel.
            // Dropping the future aborts the in-flight HTTP request.
            let result = tokio::select! {
                biased;
                _ = token.cancelled() => Err(AppError::new("已取消")),
                done = drive.upload(&path, &native_parent, &file_name, sink_trait, token.clone()) => done,
            };

            ticker.abort();
            phase_watch.abort();
            manager.cancels.lock().await.remove(&id);

            match result {
                Ok(fid) => {
                    let rapid = sink.current_phase() != "uploading";
                    manager
                        .patch(&id, &handle, move |t| {
                            t.status = "done".to_string();
                            t.transferred = t.size;
                            t.prepared = 0;
                            t.fid = fid;
                            t.rapid = rapid;
                            t.speed = 0.0;
                            t.error = None;
                        })
                        .await;
                    if announce {
                        crate::tray::notify(&handle, "上传完成", &format!("{file_name} 已上传到网盘"));
                    }
                }
                Err(err) => {
                    let canceled = token.is_cancelled();
                    // A read failure inside the provider knows no file name; the
                    // task does, so put it back before the user sees the message.
                    let message = if crate::error::is_local_file_error(&err.0) {
                        format!("读取本地文件失败：{}（{}）", path.display(), err)
                    } else {
                        err.to_string()
                    };
                    finish_failed(&manager, &handle, &id, message.clone(), canceled).await;
                    if !canceled && announce {
                        crate::tray::notify(&handle, "上传失败", &format!("{file_name}：{message}"));
                    }
                }
            }
        });

        Ok(task)
    }

    /// Re-runs the files still listed on a cross-drive task. Files that already
    /// landed are not in `task.cross` any more, so nothing is copied twice.
    pub async fn retry_cross(
        self: &Arc<Self>,
        app: AppHandle,
        from: Arc<dyn DriveProvider>,
        to: Arc<dyn DriveProvider>,
        id: &str,
    ) -> AppResult<TransferTask> {
        let task = {
            let tasks = self.tasks.read().await;
            tasks
                .get(id)
                .cloned()
                .ok_or_else(|| AppError::new("任务不存在"))?
        };
        let Some(cross) = task.cross.clone() else {
            return Err(AppError::new("该任务不是跨网盘传输"));
        };
        if cross.files.is_empty() {
            return Err(AppError::new("这个任务的文件都已经传完了"));
        }
        let remaining: u64 = cross.files.iter().map(|f| f.size).sum();
        self.patch(id, &app, |t| {
            t.status = "queued".to_string();
            t.error = None;
            t.speed = 0.0;
            t.transferred = t.size.saturating_sub(remaining);
        })
        .await;
        let job = CrossJob {
            files: cross.files.clone(),
            to_pdir_fid: cross.to_pdir_fid.clone(),
            copy: cross.copy,
            name: task.name.clone(),
        };
        let temp_root = PathBuf::from(&task.local_path);
        self.spawn_cross(app, from, to, id.to_string(), temp_root, job, task.size);
        Ok(task)
    }

    /// Copies (or moves) files between two drives by streaming them through a
    /// temporary folder: download from the source, upload to the target, then
    /// delete the source when this is a move.
    ///
    /// Nothing about the drives is assumed beyond `open_download` and `upload`,
    /// so this works for every pair without per-drive code. One task covers the
    /// whole selection: progress is the sum of the files, and the files already
    /// done are dropped from `task.cross` so a retry does not copy them twice.
    pub async fn start_cross(
        self: &Arc<Self>,
        app: AppHandle,
        from: Arc<dyn DriveProvider>,
        to: Arc<dyn DriveProvider>,
        temp_root: PathBuf,
        job: CrossJob,
        total: u64,
    ) -> AppResult<TransferTask> {
        if job.files.is_empty() {
            return Err(AppError::new("没有可传输的文件"));
        }
        let id = self.next_id().await;
        let cross = CrossRef {
            from_provider: from.id().as_str().to_string(),
            to_provider: to.id().as_str().to_string(),
            to_pdir_fid: job.to_pdir_fid.clone(),
            copy: job.copy,
            files: job.files.clone(),
        };
        let task = TransferTask {
            id: id.clone(),
            kind: if job.copy { "copy" } else { "move" }.to_string(),
            name: job.name.clone(),
            fid: None,
            local_path: temp_root.to_string_lossy().to_string(),
            remote_dir_fid: Some(job.to_pdir_fid.clone()),
            size: total,
            transferred: 0,
            speed: 0.0,
            status: "queued".to_string(),
            error: None,
            created_at: now_millis(),
            updated_at: now_millis(),
            rapid: false,
            prepared: 0,
            connections: 0,
            segments: 0,
            segments_done: 0,
            part_path: None,
            share: None,
            provider: from.id().as_str().to_string(),
            cross: Some(cross),
            parent: None,
            hidden: false,
            listing: false,
            children_total: 0,
            children_done: 0,
            children_failed: 0,
            attempts: 0,
            retry_at: None,
            pinned: false,
            limit_kbps: None,
            folder: None,
            upload_dir: None,
        };
        let task = self.insert(task).await;
        task.emit(&app);
        self.spawn_cross(app, from, to, id, temp_root, job, total);
        Ok(task)
    }

    /// The shared tail of `start_cross` and `retry_cross`: registers the cancel
    /// token and drives the files one by one on a background task.
    #[allow(clippy::too_many_arguments)]
    fn spawn_cross(
        self: &Arc<Self>,
        app: AppHandle,
        from: Arc<dyn DriveProvider>,
        to: Arc<dyn DriveProvider>,
        id: String,
        temp_root: PathBuf,
        job: CrossJob,
        total: u64,
    ) {
        // Cross-drive work counts against the *source* drive's slots.
        let provider = from.id().as_str().to_string();
        let manager = Arc::clone(self);
        let handle = app.clone();
        tokio::spawn(async move {
            let token = CancellationToken::new();
            manager.cancels.lock().await.insert(id.clone(), token.clone());
            let Some(_slot) = manager.acquire(&token, &provider).await else {
                manager.cancels.lock().await.remove(&id);
                return;
            };
            manager
                .patch(&id, &handle, |t| {
                    if t.status == "queued" {
                        t.status = "running".to_string();
                    }
                })
                .await;

            let done = Arc::new(AtomicU64::new(0));
            let ticker = spawn_ticker(
                handle.clone(),
                manager.clone(),
                id.clone(),
                done.clone(),
                total,
                Arc::new(AtomicU64::new(0)),
                None,
                None,
            );

            let mut base = 0u64;
            let mut result: AppResult<()> = Ok(());
            for file in job.files.iter() {
                if token.is_cancelled() {
                    result = Err(AppError::new("已取消"));
                    break;
                }
                let attempt = run_cross_file(
                    &from,
                    &to,
                    &temp_root,
                    file,
                    base,
                    done.clone(),
                    token.clone(),
                    None,
                )
                .await;
                match attempt {
                    Ok(()) => {
                        base += file.size;
                        // The file is on the target now: dropping it from the
                        // persisted list is what makes a retry resume.
                        manager
                            .patch(&id, &handle, |t| {
                                if let Some(cross) = t.cross.as_mut() {
                                    cross.files.retain(|f| f.fid != file.fid);
                                }
                            })
                            .await;
                        manager.persist().await;
                    }
                    Err(err) => {
                        result = Err(err);
                        break;
                    }
                }
            }

            ticker.abort();
            manager.cancels.lock().await.remove(&id);
            let _ = tokio::fs::remove_dir_all(&temp_root).await;

            match result {
                Ok(()) => {
                    // A pause that landed while the last chunk was in flight
                    // has already set "paused"; finishing the bytes must not
                    // flip the row to done behind the user's back.
                    if token.is_cancelled() {
                        manager
                            .patch(&id, &handle, |t| {
                                t.speed = 0.0;
                            })
                            .await;
                        return;
                    }
                    manager
                        .patch(&id, &handle, |t| {
                            t.status = "done".to_string();
                            t.transferred = t.size;
                            t.speed = 0.0;
                            t.error = None;
                        })
                        .await;
                    // A move only becomes a move once every byte is on the
                    // target: deleting as we go would lose files if the job
                    // died halfway.
                    if !job.copy {
                        let natives: Vec<String> =
                            job.files.iter().map(|f| f.fid.clone()).collect();
                        if let Err(err) = from.delete(&natives).await {
                            crate::ylog!("cross move: deleting source failed: {err}");
                        }
                    }
                    let verb = if job.copy { "复制" } else { "移动" };
                    crate::tray::notify(
                        &handle,
                        &format!("{verb}完成"),
                        &format!("{} 已{verb}到{}", job.name, to.id().display_name()),
                    );
                }
                Err(err) => {
                    let canceled = token.is_cancelled();
                    let msg = err.to_string();
                    manager
                        .patch(&id, &handle, move |t| {
                            if t.status == "paused" || t.status == "canceled" {
                                t.speed = 0.0;
                                return;
                            }
                            t.status = if canceled { "canceled".into() } else { "failed".into() };
                            t.error = if canceled { None } else { Some(msg) };
                            t.speed = 0.0;
                        })
                        .await;
                }
            }
        });
    }
}

/// Walks a folder on a drive and hands every file to `tx` with its path inside
/// the folder. Runs on its own task so the supervisor below never waits on a
/// listing while it could be starting downloads.
/// How many directories are listed at the same time.
///
/// One listing at a time made a folder of many small directories crawl: 24
/// downloads finished while the walker was still asking for the next folder,
/// the row flipped between "下载中" and "读取中", and the queue sat idle in
/// between. Directories are independent, so several can be in flight while the
/// files already found keep downloading.
const WALK_PARALLEL: usize = 6;

/// One `list` with the retries a rate-limited drive needs. `None` means the
/// directory is skipped after `WALK_RETRIES` attempts.
async fn list_directories(
    drive: &Arc<dyn DriveProvider>,
    fid: &str,
    token: &CancellationToken,
) -> Option<crate::providers::DirListing> {
    for attempt in 0..WALK_RETRIES {
        if token.is_cancelled() {
            return None;
        }
        match drive.list(fid).await {
            Ok(found) => return Some(found),
            Err(err) => {
                crate::ylog!("文件夹读取失败 {fid}（第 {} 次）：{err}", attempt + 1);
                if attempt + 1 < WALK_RETRIES {
                    tokio::time::sleep(std::time::Duration::from_millis(
                        WALK_BACKOFF_MS << attempt,
                    ))
                    .await;
                }
            }
        }
    }
    None
}

async fn walk_folder(
    drive: Arc<dyn DriveProvider>,
    root: String,
    prefix: PathBuf,
    tx: tokio::sync::mpsc::Sender<FolderFile>,
    token: CancellationToken,
    cache: std::collections::HashMap<String, Vec<SubDir>>,
    manifest: Option<PathBuf>,
) {
    use futures_util::StreamExt;

    type Found = (String, PathBuf, usize, Option<crate::providers::DirListing>);
    let mut queue: std::collections::VecDeque<(String, PathBuf, usize)> =
        std::collections::VecDeque::new();
    queue.push_back((root, prefix, 0));
    let mut running: futures_util::stream::FuturesUnordered<
        std::pin::Pin<Box<dyn std::future::Future<Output = Found> + Send>>,
    > = futures_util::stream::FuturesUnordered::new();

    loop {
        if token.is_cancelled() {
            return;
        }
        // Keep the pool full. Cached directories cost nothing, so they are
        // drained straight into the queue instead of a worker slot.
        while running.len() < WALK_PARALLEL {
            let Some((fid, dir, depth)) = queue.pop_front() else {
                break;
            };
            if depth > FOLDER_MAX_DEPTH {
                continue;
            }
            // Already listed in an earlier run: its files are in the sidecar and
            // its children are cached, so there is nothing to ask the drive for.
            if let Some(subs) = cache.get(&fid) {
                for sub in subs {
                    queue.push_back((
                        sub.fid.clone(),
                        dir.join(crate::paths::safe_component(&sub.name)),
                        depth + 1,
                    ));
                }
                continue;
            }
            let drive = Arc::clone(&drive);
            let token = token.clone();
            let job_fid = fid;
            running.push(Box::pin(async move {
                let found = list_directories(&drive, &job_fid, &token).await;
                (job_fid, dir, depth, found)
            }));
        }
        let Some((fid, dir, depth, found)) = running.next().await else {
            break;
        };
        if token.is_cancelled() {
            return;
        }
        let Some(listing) = found else {
            continue;
        };
        let mut subs: Vec<SubDir> = Vec::new();
        for entry in listing.entries {
            if token.is_cancelled() {
                return;
            }
            let name = crate::paths::safe_component(&entry.name);
            let native = crate::providers::native_of(&entry.fid);
            if entry.is_dir {
                subs.push(SubDir {
                    fid: native.clone(),
                    name: name.clone(),
                });
                if depth < FOLDER_MAX_DEPTH {
                    queue.push_back((native, dir.join(name), depth + 1));
                }
                continue;
            }
            let file = FolderFile {
                fid: native,
                name,
                relative_dir: dir.clone(),
                size: entry.size,
            };
            if tx.send(file).await.is_err() {
                return;
            }
        }
        // Written after the files, never before: on resume the cache is trusted
        // to mean "everything below is in the sidecar".
        if let Some(path) = &manifest {
            append_dir_record(path, &fid, &subs).await;
        }
    }
}

/// Bytes the folder really has on disk.
///
/// `stored` holds what each file reached in a settled attempt, `live` what the
/// running children report. Taking the larger of the two is what keeps a
/// resumed file from being counted twice — once for the bytes it had when it
/// was paused and again for the whole file now.
/// One file found by the folder-upload walker.
#[derive(Debug, Clone)]
struct LocalFile {
    /// Path inside the uploaded directory (empty for the root itself).
    relative: PathBuf,
    /// Absolute path on disk.
    absolute: PathBuf,
    name: String,
    size: u64,
}

/// Lists a local tree for upload. Symlinks are followed only as files, and
/// dotfiles are skipped — the same rules the single-file uploader applies.
async fn scan_local(root: &Path) -> AppResult<Vec<LocalFile>> {
    let mut out: Vec<LocalFile> = Vec::new();
    let mut queue: std::collections::VecDeque<(PathBuf, PathBuf)> =
        std::collections::VecDeque::new();
    queue.push_back((root.to_path_buf(), PathBuf::new()));
    while let Some((dir, prefix)) = queue.pop_front() {
        let mut reader = tokio::fs::read_dir(&dir).await?;
        while let Some(entry) = reader.next_entry().await? {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = entry.metadata().await else {
                continue;
            };
            let relative = prefix.join(&name);
            if meta.is_dir() {
                if relative.components().count() > FOLDER_MAX_DEPTH {
                    continue;
                }
                queue.push_back((path, relative));
            } else if meta.is_file() {
                out.push(LocalFile {
                    relative,
                    absolute: path,
                    name,
                    size: meta.len(),
                });
                if out.len() > UPLOAD_MAX_FILES {
                    return Err(AppError::new(
                        "文件夹里文件过多（超过 20000 个），请分批上传",
                    ));
                }
            }
        }
    }
    Ok(out)
}

/// Remote folders and file names seen during one folder upload, so a tree of
/// 3000 files costs one listing per folder instead of one per file.
#[derive(Default)]
struct RemoteDirs {
    /// folder fid → (file name, size)
    files: std::collections::HashMap<String, Vec<(String, u64)>>,
    /// folder fid → (subfolder name, fid)
    subdirs: std::collections::HashMap<String, Vec<(String, String)>>,
}

impl RemoteDirs {
    async fn ensure_listed(
        &mut self,
        drive: &Arc<dyn DriveProvider>,
        fid: &str,
    ) -> AppResult<()> {
        if self.files.contains_key(fid) {
            return Ok(());
        }
        let page = drive.list(fid).await?;
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        for entry in page.entries {
            if entry.is_dir {
                dirs.push((
                    entry.name.clone(),
                    crate::providers::native_of(&entry.fid).to_string(),
                ));
            } else {
                files.push((entry.name, entry.size));
            }
        }
        self.files.insert(fid.to_string(), files);
        self.subdirs.insert(fid.to_string(), dirs);
        Ok(())
    }

    /// Id of `name` below `parent`, created when missing.
    async fn child(
        &mut self,
        drive: &Arc<dyn DriveProvider>,
        parent: &str,
        name: &str,
    ) -> AppResult<String> {
        self.ensure_listed(drive, parent).await?;
        if let Some(fid) = self
            .subdirs
            .get(parent)
            .and_then(|list| list.iter().find(|(n, _)| n == name))
            .map(|(_, fid)| fid.clone())
        {
            return Ok(fid);
        }
        let qualified = drive.make_dir(parent, name).await?;
        let fid = crate::providers::native_of(&qualified).to_string();
        self.subdirs
            .entry(parent.to_string())
            .or_default()
            .push((name.to_string(), fid.clone()));
        self.files.entry(fid.clone()).or_default();
        Ok(fid)
    }

    fn file_size(&self, fid: &str, name: &str) -> Option<u64> {
        self.files
            .get(fid)
            .and_then(|list| list.iter().find(|(n, _)| n == name))
            .map(|(_, size)| *size)
    }

    fn remember(&mut self, fid: &str, name: &str, size: u64) {
        self.files
            .entry(fid.to_string())
            .or_default()
            .push((name.to_string(), size));
    }
}

/// `name (2).ext`, `name (3).ext`, … skipping every candidate `taken` claims.
fn unique_remote_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(index) if index > 0 => (&name[..index], &name[index..]),
        _ => (name, ""),
    };
    for round in 2..1000 {
        let candidate = format!("{stem} ({round}){ext}");
        if !taken(&candidate) {
            return candidate;
        }
    }
    format!("{stem} ({}){ext}", now_millis())
}

/// Creates the remote folders for one local file, decides its remote name and
/// says whether it has to be sent at all. `Ok(None)` means "already there".
async fn prepare_upload(
    drive: &Arc<dyn DriveProvider>,
    dir: &UploadDirRef,
    file: &LocalFile,
    dirs: &mut RemoteDirs,
    skip_ahead: &mut std::collections::HashSet<String>,
) -> AppResult<Option<(String, String)>> {
    let mut parent = dir.pdir_fid.clone();
    let sub = file.relative.parent().unwrap_or(Path::new(""));
    for part in sub.components() {
        let name = part.as_os_str().to_string_lossy().to_string();
        if name.is_empty() {
            continue;
        }
        parent = dirs.child(drive, &parent, &name).await?;
    }
    dirs.ensure_listed(drive, &parent).await?;
    let policy = if dir.conflict.is_empty() {
        "rename"
    } else {
        dir.conflict.as_str()
    };
    let name = file.name.clone();
    match dirs.file_size(&parent, &name) {
        None => {
            dirs.remember(&parent, &name, file.size);
            Ok(Some((parent, name)))
        }
        Some(_) if policy == "overwrite" => Ok(Some((parent, name))),
        // Same name and same size: this is the file a previous attempt already
        // uploaded (or the user ran the upload twice). Sending it again would
        // only create a duplicate.
        Some(size) if size == file.size || policy == "skip" => {
            skip_ahead.insert(name);
            Ok(None)
        }
        Some(_) => {
            let unique = unique_remote_name(&name, |candidate| {
                dirs.file_size(&parent, candidate).is_some()
            });
            dirs.remember(&parent, &unique, file.size);
            Ok(Some((parent, unique)))
        }
    }
}

fn folder_bytes(
    stored: &std::collections::HashMap<String, u64>,
    live: &[(String, u64)],
) -> u64 {
    let mut bytes: u64 = stored.values().sum();
    for (key, transferred) in live {
        let known = stored.get(key).copied().unwrap_or(0);
        if *transferred > known {
            bytes += transferred - known;
        }
    }
    bytes
}

/// Identity of a file inside the folder: two records with the same key are the
/// same target on disk.
/// A drive refused a file for a reason no retry can fix (a 0-byte file on
/// 百度网盘 is the common one). Counting those as failures made a 24/25 folder
/// look broken, so they are reported as skipped instead.
fn is_unsupported_upload(reason: &str) -> bool {
    reason.contains("空文件") || reason.contains("0 字节") || reason.contains("empty file")
}

fn file_key(relative_dir: &Path, name: &str) -> String {
    format!("{}/{}", relative_dir.to_string_lossy(), name)
}

/// Keys of the files a previous run left half-written in `dir`.
///
/// A resumed folder drains these before it continues the walk, so pressing
/// continue visibly continues the file that was downloading when it stopped.
async fn pending_partials(dir: &Path) -> std::collections::HashSet<String> {
    let mut keys = std::collections::HashSet::new();
    let mut queue = vec![(dir.to_path_buf(), PathBuf::new(), 0usize)];
    while let Some((path, relative, depth)) = queue.pop() {
        if depth > FOLDER_MAX_DEPTH {
            continue;
        }
        let Ok(mut entries) = tokio::fs::read_dir(&path).await else {
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            let Ok(kind) = entry.file_type().await else {
                continue;
            };
            if kind.is_dir() {
                queue.push((entry.path(), relative.join(&name), depth + 1));
            } else if let Some(stem) = name.strip_suffix(".part") {
                keys.insert(file_key(&relative, stem));
            }
        }
    }
    keys
}

/// A file already sitting on disk at its final size counts as downloaded, so a
/// resumed folder skips it without asking the drive anything.
async fn file_complete(path: &Path, size: u64) -> bool {
    // A drive that does not report sizes (some listings say 0) would otherwise
    // look "unfinished" forever and re-download the file next to the copy it
    // already made — which is how a resumed folder's byte counts doubled.
    if size == 0 {
        return tokio::fs::metadata(path).await.is_ok();
    }
    tokio::fs::metadata(path)
        .await
        .map(|meta| meta.len() == size)
        .unwrap_or(false)
}

/// Reads a folder listing that finished being written. A truncated listing (no
/// end marker) returns `None`: the folder would look complete while the rest of
/// it was never seen.
async fn read_listing(path: &Path) -> Option<Listing> {
    let text = tokio::fs::read_to_string(path).await.ok()?;
    let mut files = Vec::new();
    let mut dirs = std::collections::HashMap::new();
    let mut complete = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            // A line we cannot read means the file was written by a version that
            // knew fields this one does not; replaying it would silently drop
            // files, so the folder gets walked again instead.
            return None;
        };
        if value.get("end").and_then(|v| v.as_bool()).unwrap_or(false) {
            complete = true;
            continue;
        }
        // A directory record: this listing finished, so its files are already
        // in the file records and its children are known without asking again.
        if let Some(dir) = value.get("dir").and_then(|v| v.as_str()) {
            let subs = value
                .get("subs")
                .and_then(|v| serde_json::from_value::<Vec<SubDir>>(v.clone()).ok())
                .unwrap_or_default();
            dirs.insert(dir.to_string(), subs);
            continue;
        }
        match serde_json::from_value::<FolderFile>(value) {
            Ok(file) => files.push(file),
            Err(_) => return None,
        }
    }
    Some(Listing {
        files,
        dirs,
        complete,
    })
}

/// Appends one directory record to a folder's sidecar.
async fn append_dir_record(path: &Path, dir: &str, subs: &[SubDir]) {
    let line = serde_json::json!({ "dir": dir, "subs": subs });
    append_line(path, &line).await;
}

/// Creates the manifest's parent directory if it is missing.
///
/// The sidecar lives in `<store>/folders/`, which is not created anywhere at
/// startup. Without this a fresh install wrote nothing: `OpenOptions::create`
/// failed with ENOENT because the parent did not exist, and the error was
/// swallowed — so the listing was never saved and a resume re-walked the whole
/// tree. `create_dir_all` is a no-op once the directory exists, so calling it
/// on every write costs one stat per file, which is negligible next to the
/// network listing that produced the line.
async fn ensure_manifest_dir(path: &Path) {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
    }
}

async fn append_line(path: &Path, value: &serde_json::Value) {
    ensure_manifest_dir(path).await;
    let Ok(mut line) = serde_json::to_vec(value) else {
        return;
    };
    line.push(b'\n');
    if let Ok(mut handle) = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await
    {
        let _ = handle.write_all(&line).await;
    }
}

/// Appends one file to a folder's sidecar listing.
async fn append_manifest(path: &Path, file: &FolderFile) {
    ensure_manifest_dir(path).await;
    let Ok(mut line) = serde_json::to_vec(file) else {
        return;
    };
    line.push(b'\n');
    if let Ok(mut handle) = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await
    {
        let _ = handle.write_all(&line).await;
    }
}

/// Marks a sidecar listing as complete, which is what makes it replayable.
async fn append_manifest_end(path: &Path) {
    ensure_manifest_dir(path).await;
    if let Ok(mut handle) = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await
    {
        let _ = handle.write_all(b"{\"end\":true}\n").await;
    }
}

/// Test hook: runs a cross-drive batch without a Tauri app handle so the live
/// probes can exercise the real streaming path end to end.
#[cfg(test)]
pub async fn run_cross_direct(
    from: Arc<dyn DriveProvider>,
    to: Arc<dyn DriveProvider>,
    temp_root: PathBuf,
    job: CrossJob,
) -> AppResult<()> {
    let done = Arc::new(AtomicU64::new(0));
    let token = CancellationToken::new();
    let mut base = 0u64;
    for file in job.files.iter() {
        run_cross_file(&from, &to, &temp_root, file, base, done.clone(), token.clone(), None)
            .await?;
        base += file.size;
    }
    if !job.copy {
        let natives: Vec<String> = job.files.iter().map(|f| f.fid.clone()).collect();
        from.delete(&natives).await?;
    }
    let _ = tokio::fs::remove_dir_all(&temp_root).await;
    Ok(())
}

/// Streams one file from the source drive to the target drive.
///
/// The bytes land in a temp file first because every drive's uploader wants a
/// local path; the file is removed as soon as it is up so a long selection does
/// not pile up on disk. Progress is reported in the selection's coordinate
/// system (`base` is the bytes of the files already finished).
#[allow(clippy::too_many_arguments)]
async fn run_cross_file(
    from: &Arc<dyn DriveProvider>,
    to: &Arc<dyn DriveProvider>,
    temp_root: &Path,
    file: &CrossFile,
    base: u64,
    done: Arc<AtomicU64>,
    token: CancellationToken,
    stats: Option<Arc<crate::engine::Stats>>,
) -> AppResult<()> {
    tokio::fs::create_dir_all(temp_root).await?;
    let name = crate::paths::safe_component(&file.name);
    let temp = temp_root.join(&name);
    let part = with_suffix(&temp, ".part");

    run_provider_download(
        from,
        &file.fid,
        &part,
        &temp,
        file.size,
        Arc::clone(&done),
        token.clone(),
        base,
        stats,
        None,
    )
    .await
    .map_err(|err| AppError::new(format!("{}：{err}", file.name)))?;

    let sink = Arc::new(OffsetSink {
        base,
        inner: Arc::clone(&done),
    });
    let uploaded = to
        .upload(&temp, &file.to_parent, &file.name, sink, token.clone())
        .await
        .map_err(|err| AppError::new(format!("{}：{err}", file.name)));
    let _ = tokio::fs::remove_file(&temp).await;
    uploaded?;
    Ok(())
}

/// Reports `base + bytes` to the task counter.
/// Uploads report bytes as they go, so the cap is applied there: the wrapper
/// waits out any surplus before handing the progress to the real sink (which is
/// what the providers call after each part).
/// Test hook: the same throttled sink the upload path uses, so a probe can
/// measure the cap without starting a whole task.
#[cfg(test)]
pub fn throttled_sink(done: Arc<AtomicU64>) -> Arc<dyn crate::providers::UploadSink> {
    Arc::new(ThrottledSink {
        inner: Arc::new(crate::providers::CounterSink::new(done)),
        started: Instant::now(),
        cap: None,
        provider: "probe".to_string(),
    })
}

struct ThrottledSink {
    inner: Arc<crate::providers::CounterSink>,
    started: Instant,
    /// Per-task cap (bytes/s). `None` uses the drive's cap, else the global one.
    cap: Option<u64>,
    /// Which drive this upload belongs to, for its own cap.
    provider: String,
}

impl UploadSink for ThrottledSink {
    fn phase(&self, phase: &str) {
        self.inner.phase(phase);
    }

    fn progress(&self, bytes: u64) {
        // The drive's own cap replaces the global one (a vendor throttle is per
        // vendor); the per-task limit still wins over both.
        let global = match drive_cap(&self.provider, true) {
            Some(own) => own,
            None => upload_speed_limit_bytes(),
        };
        let cap = match self.cap {
            Some(own) => {
                if global == 0 { own } else { global.min(own) }
            }
            None => global,
        };
        if cap > 0 && bytes > 0 {
            let budget = Duration::from_secs_f64(bytes as f64 / cap as f64);
            let elapsed = self.started.elapsed();
            if budget > elapsed {
                wait_sync(budget - elapsed);
            }
        }
        self.inner.progress(bytes);
    }
}

/// Sleeps inside a sync trait method without stalling the whole runtime.
///
/// `UploadSink::progress` is called from provider stream closures that cannot
/// await, so the cap has to block somewhere. On a multi-threaded runtime
/// `block_in_place` hands the worker's other tasks to a fresh thread first; a
/// current-thread runtime (the unit tests) has nothing to hand off, so it just
/// parks.
fn wait_sync(duration: Duration) {
    let multi = tokio::runtime::Handle::try_current()
        .map(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        .unwrap_or(false);
    if multi {
        tokio::task::block_in_place(|| std::thread::sleep(duration));
    } else {
        std::thread::sleep(duration);
    }
}

struct OffsetSink {
    base: u64,
    inner: Arc<AtomicU64>,
}

impl UploadSink for OffsetSink {
    fn phase(&self, _phase: &str) {}

    fn progress(&self, bytes: u64) {
        self.inner.store(self.base + bytes, Ordering::Relaxed);
    }
}

/// Errors worth another attempt: dropped or stalled connections, truncated
/// bodies, DNS hiccups. A server verdict (bad cookie, missing file, hash
/// mismatch) is never retried — it would fail identically every time.
fn is_retryable(err: &AppError) -> bool {
    // An expired login cannot be fixed by trying again: retrying it was why a
    // dead session showed up as a progress bar that never moved.
    if crate::error::is_auth_error(&err.0) {
        return false;
    }
    let text = err.0.to_lowercase();
    // A verdict that will not change on a second attempt. These are checked
    // first: a message can mention a connection ("连接已关闭，写入磁盘失败")
    // while the real problem is the disk.
    const TERMINAL: [&str; 15] = [
        "登录状态",
        "校验失败",
        "不一致",
        "磁盘空间",
        "空间不足",
        "拒绝访问",
        "没有权限",
        "无权限",
        "不存在",
        "不支持",
        "不允许",
        "违规",
        "找不到",
        "forbidden",
        "not found",
    ];
    if TERMINAL.iter().any(|needle| text.contains(needle)) {
        return false;
    }
    const NEEDLES: [&str; 23] = [
        "timed out",
        "timeout",
        "connection",
        "reset",
        "broken pipe",
        "unexpected eof",
        "incomplete",
        "下载不完整",
        "http 5",
        "decode",
        "dns",
        "temporar",
        // A segmented attempt that ran out of rounds is worth resuming: the
        // sidecar keeps every finished segment, so the next attempt continues
        // where this one stopped instead of starting over.
        "分段下载",
        "链接已失效",
        "连接过慢",
        "连接中断",
        "网络",
        "超时",
        "限流",
        "too many requests",
        "429",
        "不可用",
        "temporarily",
    ];
    NEEDLES.iter().any(|needle| text.contains(needle)) || transient_status(&text)
}

/// A bare "503" in the message counts, but only as a standalone number: a
/// byte count ("已下载 500 字节") must not look like an HTTP status.
fn transient_status(text: &str) -> bool {
    ["429", "500", "502", "503", "504"].iter().any(|code| {
        text.match_indices(code).any(|(at, _)| {
            let before = text[..at].chars().next_back();
            let after = text[at + code.len()..].chars().next();
            before.is_none_or(|c| !c.is_ascii_digit())
                && after.is_none_or(|c| !c.is_ascii_digit())
        })
    })
}

async fn finish_failed(
    manager: &Arc<TransferManager>,
    app: &AppHandle,
    id: &str,
    message: String,
    canceled: bool,
) {
    let now = now_millis();
    let mut retried = 0u32;
    // The drive's name and whether this failure was a dead session: both are
    // only known inside the patch closure, and the alert has to fire after.
    let mut expired: Option<(String, String)> = None;
    manager
        .patch(id, app, |t| {
            t.speed = 0.0;
            t.listing = false;
            if canceled {
                t.status = "canceled".into();
                t.error = None;
                return;
            }
            // A timeout, a dropped connection or a drive's rate limit is worth
            // another go: the supervisor picks the task up once `retry_at`
            // passes, so the user does not have to babysit an overnight queue.
            if resumable_kind(t) && retryable(&message) && t.attempts < MAX_AUTO_RETRIES {
                t.attempts += 1;
                retried = t.attempts;
                t.status = "queued".into();
                t.retry_at = Some(now + retry_delay(t.attempts));
                t.error = Some(message.clone());
            } else {
                t.status = "failed".into();
                t.error = Some(message.clone());
            }
            if !canceled && crate::error::is_auth_error(&message) {
                let name = crate::providers::ProviderId::parse(&t.provider)
                    .map(|id| id.display_name().to_string())
                    .unwrap_or_else(|| t.provider.clone());
                t.status = "failed".into();
                t.retry_at = None;
                t.error = Some(format!(
                    "{name}的登录状态已过期，请到「设置 → 网盘」重新登录后再点继续。（{message}）"
                ));
                expired = Some((t.provider.clone(), name));
            }
        })
        .await;
    if let Some((provider, name)) = expired {
        crate::ylog!("{provider}: 传输因登录失效中止，已提示用户重新登录");
        let _ = app.emit(
            "auth://expired",
            serde_json::json!({ "provider": provider, "name": name }),
        );
        if announce_auth_alert(&provider) {
            crate::tray::notify(
                app,
                "登录已过期",
                &format!("{name} 的登录状态失效了，传输已暂停。请到「设置 → 网盘」重新登录。"),
            );
        }
    }
    if retried > 0 {
        crate::ylog!("{} 失败，第 {retried} 次自动重试：{message}", id);
    }
}

/// One alert per drive per run: three files of the same folder failing on a
/// dead session is one problem, not three notifications.
fn announce_auth_alert(provider: &str) -> bool {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    match seen.lock() {
        Ok(mut seen) => seen.insert(provider.to_string()),
        Err(_) => true,
    }
}

/// Keeps the speed readout from blinking.
///
/// A segmented download stalls for a few hundred milliseconds all the time —
/// between segment hand-offs, while a fresh url is minted, on the first slow
/// bytes of a range. The smoothed rate then dips under 1 B/s, the UI has
/// nothing to show and prints a dash, and the next tick puts a number back:
/// that is the flicker. Holding the last real rate for a short grace period
/// removes it, while a task that really stopped still falls to zero.
struct SpeedHold {
    value: f64,
    at: Instant,
}

impl SpeedHold {
    fn new() -> Self {
        Self {
            value: 0.0,
            at: Instant::now(),
        }
    }

    /// Drops the remembered rate — a retry or a new baseline means the old
    /// number described different bytes.
    fn reset(&mut self) {
        self.value = 0.0;
        self.at = Instant::now();
    }

    fn apply(&mut self, instant: f64, now: Instant, grace: Duration) -> f64 {
        if instant >= 1.0 {
            self.value = instant;
            self.at = now;
            return instant;
        }
        if self.value > 0.0 && now.duration_since(self.at) < grace {
            return self.value;
        }
        self.value = 0.0;
        0.0
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_ticker(
    app: AppHandle,
    manager: Arc<TransferManager>,
    id: String,
    done: Arc<AtomicU64>,
    total: u64,
    epoch: Arc<AtomicU64>,
    prepared: Option<Arc<AtomicU64>>,
    stats: Option<Arc<crate::engine::Stats>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // Speed is measured over a ~1.2s sliding window and then smoothed, so
        // a single stalled 400ms tick no longer drops the readout to 0 (which
        // the UI renders as "—" and made speed/ETA flicker every other frame).
        const TICK_MS: u64 = 400;
        const WINDOW: u64 = 3;
        /// Long enough to cover a url refresh or a slow first range, short
        /// enough that a real stop shows up as a dash quickly.
        const SPEED_HOLD: Duration = Duration::from_millis(2500);
        /// No byte moved for this long while the task claims to be running.
        const STALL_LIMIT: Duration = Duration::from_secs(120);
        let mut samples: std::collections::VecDeque<u64> = std::collections::VecDeque::new();
        let mut last_at = Instant::now();
        let mut last = done.load(Ordering::Relaxed);
        let mut smoothed = 0.0f64;
        let mut hold = SpeedHold::new();
        let mut moved_at = Instant::now();
        let mut stalled = false;
        let mut interval = tokio::time::interval(Duration::from_millis(TICK_MS));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut seen_epoch = epoch.load(Ordering::Relaxed);
        loop {
            interval.tick().await;
            let now = Instant::now();
            let current = done.load(Ordering::Relaxed);
            // A retry rewinds the counter to the bytes already on disk. Treat
            // that as a new baseline instead of reporting those bytes as fresh
            // throughput (which showed up as a multi-MB/s spike).
            let current_epoch = epoch.load(Ordering::Relaxed);
            if current != last {
                moved_at = now;
            }
            // A dead session used to leave a bar sitting still forever, with no
            // error to explain it. Two minutes of a *running* task moving zero
            // bytes is not slow, it is stuck: say so and stop.
            if now.duration_since(moved_at) > STALL_LIMIT && current == last {
                stalled = true;
            }
            if current_epoch != seen_epoch || current < last {
                seen_epoch = current_epoch;
                samples.clear();
                last = current;
                last_at = now;
                smoothed = 0.0;
                hold.reset();
                continue;
            }
            let elapsed = now.duration_since(last_at).as_secs_f64();
            let delta = current.saturating_sub(last);
            samples.push_back(delta);
            while samples.len() > WINDOW as usize {
                samples.pop_front();
            }
            last = current;
            last_at = now;

            let window_secs = elapsed * samples.len() as f64;
            let instant = if window_secs > 0.05 {
                samples.iter().sum::<u64>() as f64 / window_secs
            } else {
                0.0
            };
            // Exponential smoothing: new samples move the needle a quarter of
            // the way, and a full stall decays instead of snapping.
            smoothed = if smoothed <= 0.0 {
                instant
            } else {
                smoothed + (instant - smoothed) * 0.25
            };
            // Below 1 B/s is a stall, not a speed: keep the last real rate for
            // a moment so the row does not blink between a number and a dash.
            smoothed = hold.apply(smoothed, now, SPEED_HOLD);
            // A paused row must not keep showing throughput: the worker is gone
            // but this ticker still runs until the cancel unwinds, and its next
            // sample used to write a stale speed back onto the paused task.
            let mut still_active = true;
            manager
                .patch(&id, &app, |t| {
                    if !matches!(t.status.as_str(), "queued" | "running" | "hashing") {
                        still_active = false;
                        t.speed = 0.0;
                        return;
                    }
                    if t.size == 0 && total > 0 {
                        t.size = total;
                    }
                    t.transferred = if t.size > 0 { current.min(t.size) } else { current };
                    t.speed = smoothed;
                    if let Some(prepared) = prepared.as_ref() {
                        t.prepared = prepared.load(Ordering::Relaxed);
                    }
                    if let Some(stats) = stats.as_ref() {
                        t.connections = stats.connections();
                        t.segments = stats.segments();
                        t.segments_done = stats.finished();
                    }
                })
                .await;
            if !still_active {
                return;
            }
            if stalled {
                crate::ylog!("{id} 连续 120 秒没有数据进出，判定为卡住");
                manager.patch(&id, &app, |t| {
                    t.status = "failed".to_string();
                    t.speed = 0.0;
                    t.retry_at = None;
                    t.error = Some(
                        "任务卡住了：两分钟没有任何数据进出，可能是登录失效、网络中断或网盘限流，请检查后点继续。"
                            .to_string(),
                    );
                })
                .await;
                crate::tray::notify(
                    &app,
                    "传输卡住了",
                    "两分钟没有任何数据进出，任务已停止，检查后可以点继续。",
                );
                return;
            }
        }
    })
}

/// Streams a file from any drive into `part`, resuming from whatever is already
/// on disk.
///
/// The provider hands back a stream already positioned at `start`, so resume,
/// retry and progress are identical for every drive — the only drive-specific
/// part (building the request, minting the url) stays inside the provider.
#[allow(clippy::too_many_arguments)]
async fn run_provider_download(
    drive: &Arc<dyn DriveProvider>,
    fid: &str,
    part_path: &Path,
    final_path: &Path,
    size: u64,
    done: Arc<AtomicU64>,
    token: CancellationToken,
    base: u64,
    stats: Option<Arc<crate::engine::Stats>>,
    cap: Option<u64>,
) -> AppResult<()> {
    let mut start = 0u64;
    if let Ok(meta) = tokio::fs::metadata(part_path).await {
        start = meta.len();
    }
    // The provider expects a native id; the qualified form is what the transfer
    // record carries, so strip it here. Done before the completeness check:
    // that check needs the source fingerprint, which is built from this id.
    let native = crate::providers::native_of(fid);
    // A length equal to the file is *not* proof of completeness any more: the
    // segmented engine preallocates the file, so a run that died halfway leaves
    // it full of holes at exactly `size`. The sidecar is the only thing that
    // knows whether the bytes are really there — and which file they belong to.
    if size > 0 && start == size && start > 0 {
        let identity = crate::engine::source::provider_source(
            Arc::clone(drive),
            native.clone(),
            part_path.display().to_string(),
        )
        .fingerprint();
        match crate::engine::resume_state(part_path, size, &identity) {
            crate::engine::ResumeState::Finished => {
                tokio::fs::rename(part_path, final_path).await?;
                done.store(base + size, Ordering::Relaxed);
                return Ok(());
            }
            // Work remains. Hand the offset to the engine, which resumes from
            // its own plan; starting at `size` would read as "already done".
            crate::engine::ResumeState::Partial => start = 0,
            crate::engine::ResumeState::None => {
                if !crate::engine::has_sidecar(part_path) {
                    // Full length and no sidecar at all: the engine never got
                    // to write one, which only happens when the file was
                    // written sequentially (below the segmentation floor, or
                    // a drive that cannot range). Those bytes are whole — the
                    // app was killed after the last byte but before the rename.
                    // Rename it into place instead of re-downloading it, which
                    // is exactly what made a folder of images re-fetch every
                    // finished photo on the next resume.
                    tokio::fs::rename(part_path, final_path).await?;
                    done.store(base + size, Ordering::Relaxed);
                    return Ok(());
                }
                // A sidecar exists but does not belong to this file (stale,
                // or a different file's plan under the same name): the bytes
                // underneath cannot be trusted. Re-fetch from zero.
                start = 0;
            }
        }
    }
    if size > 0 && start > size {
        // A partial longer than the file cannot be a prefix of it (an earlier
        // attempt appended a body the server sent from byte 0, or the file
        // shrank upstream). Truncating to `size` would keep the wrong bytes.
        let _ = tokio::fs::remove_file(part_path).await;
        start = 0;
        done.store(base, Ordering::Relaxed);
    }

    done.store(base + start, Ordering::Relaxed);

    // Drives that serve byte ranges get the segmented engine, which is where
    // the throughput comes from. It returns `Ok(false)` when the file is too
    // small or the drive turns out not to honour ranges, and then everything
    // below runs exactly as before.
    if start == 0 && size > 0 {
        let provider = provider_of(fid);
        let source = crate::engine::source::provider_source(
            Arc::clone(drive),
            native.clone(),
            part_path.display().to_string(),
        );
        let segmented = crate::engine::download_with_stats(
            Arc::clone(drive),
            source,
            provider,
            part_path,
            size,
            Arc::clone(&done),
            base,
            token.clone(),
            stats,
            cap,
        )
        .await;
        match segmented {
            Ok(true) => {
                let written = tokio::fs::metadata(part_path)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                if written != size {
                    return Err(AppError::new(format!(
                        "下载不完整：已下载 {written} / {size} 字节"
                    )));
                }
                tokio::fs::rename(part_path, final_path).await?;
                done.store(base + written, Ordering::Relaxed);
                return Ok(());
            }
            // The engine gave up. Falling through to the single stream would be
            // wrong: it reopens with `File::create`, which truncates a file the
            // engine had preallocated to full length, while the sidecar still
            // describes segments that are now zero-filled — a later resume would
            // trust that plan and hand back a file of the right length with
            // holes in it. Returning the error instead lets the caller's retry
            // loop re-enter the engine, which resumes from the sidecar.
            Err(err) => return Err(err),
            // The drive turned out not to honour ranges (or the file is too
            // small to be worth splitting): the single stream below runs
            // exactly as it did before segmentation existed.
            Ok(false) => {}
        }
    }

    // A drive that refuses the Range means the byte offset cannot be trusted:
    // drop the partial and fetch the whole file rather than appending garbage.
    let DownloadHandle {
        size: reported,
        md5,
        stream,
    } = match drive.open_download(&native, start).await {
        Ok(handle) => handle,
        // Only a server that refuses `Range` justifies starting over. Every
        // other failure (404, expired auth, quota, file deleted) used to drop
        // the partial as well, throwing away good bytes *and* hiding the reason.
        Err(err) if start > 0 && err.to_string() == RANGE_IGNORED => {
            let _ = tokio::fs::remove_file(part_path).await;
            start = 0;
            done.store(base, Ordering::Relaxed);
            drive.open_download(&native, 0).await?
        }
        Err(err) => return Err(err),
    };
    let total = if size > 0 { size } else { reported };

    write_stream(stream, part_path, start, total, done.clone(), base, &token).await?;

    let written = tokio::fs::metadata(part_path).await.map(|m| m.len()).unwrap_or(0);
    if total > 0 && written != total {
        return Err(AppError::new(format!(
            "下载不完整：已下载 {written} / {total} 字节"
        )));
    }
    // Only verify when the drive publishes a trustworthy md5 (Quark shares do
    // not, which is why they go through `run_share_download` instead).
    if let Some(expected) = md5.as_deref().filter(|v| !v.trim().is_empty()) {
        let actual = md5_file(part_path).await?;
        if !actual.eq_ignore_ascii_case(expected) {
            let _ = tokio::fs::remove_file(part_path).await;
            return Err(AppError::new("文件校验失败（MD5 不一致），已删除临时文件"));
        }
    }
    tokio::fs::rename(part_path, final_path).await?;
    done.store(base + written, Ordering::Relaxed);
    Ok(())
}

/// Test hook: the download path without a task record, so the live probes can
/// measure it directly.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub async fn run_provider_download_for_test(
    drive: &Arc<dyn DriveProvider>,
    fid: &str,
    part_path: &Path,
    final_path: &Path,
    size: u64,
    done: Arc<AtomicU64>,
    token: CancellationToken,
) -> AppResult<()> {
    run_provider_download(drive, fid, part_path, final_path, size, done, token, 0, None, None).await
}

/// Drains `stream` into `part_path`, appending at `start` and reporting progress.
/// `base` shifts the reported counter so a batch of files can share one number.
async fn write_stream(
    mut stream: BoxStream,
    part_path: &Path,
    start: u64,
    total: u64,
    done: Arc<AtomicU64>,
    base: u64,
    token: &CancellationToken,
) -> AppResult<()> {
    use futures_util::StreamExt;
    let _ = total;
    let mut file = if start > 0 {
        tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(part_path)
            .await?
    } else {
        tokio::fs::File::create(part_path).await?
    };
    let mut written = start;
    let started = Instant::now();
    loop {
        let chunk = tokio::select! {
            biased;
            _ = token.cancelled() => return Err(AppError::new("已取消")),
            item = stream.next() => item,
        };
        match chunk {
            Some(Ok(bytes)) => {
                file.write_all(&bytes).await?;
                written += bytes.len() as u64;
                done.store(base + written, Ordering::Relaxed);
                throttle(started, written.saturating_sub(start)).await;
            }
            Some(Err(err)) => return Err(err),
            None => break,
        }
    }
    file.flush().await?;
    Ok(())
}

/// Share downloads: the provider mints a url (and whatever headers the CDN
/// wants), the engine streams it and keeps resume/retry/progress. md5 is never
/// verified here — Quark's share API publishes hashes that do not match the
/// served bytes.
#[allow(clippy::too_many_arguments)]
async fn run_share_download(
    drive: &Arc<dyn DriveProvider>,
    share: &ShareRef,
    fid: &str,
    part_path: &Path,
    final_path: &Path,
    mut size: u64,
    done: Arc<AtomicU64>,
    token: CancellationToken,
    stats: Option<Arc<crate::engine::Stats>>,
    cap: Option<u64>,
) -> AppResult<()> {
    let mut start = 0u64;
    if let Ok(meta) = tokio::fs::metadata(part_path).await {
        start = meta.len();
    }
    // Same caveat as `run_provider_download`: the engine preallocates, so a
    // partial at full length may still be a sparse file.
    if size > 0 && start == size && start > 0 {
        let identity = crate::engine::source::share_source(
            Arc::clone(drive),
            share.clone(),
            fid.to_string(),
            part_path.display().to_string(),
        )
        .fingerprint();
        match crate::engine::resume_state(part_path, size, &identity) {
            // Only a plan that says every segment landed proves the file is
            // whole; a preallocated file with no plan is sparse.
            crate::engine::ResumeState::Finished => {
                tokio::fs::rename(part_path, final_path).await?;
                done.store(size, Ordering::Relaxed);
                return Ok(());
            }
            crate::engine::ResumeState::Partial => start = 0,
            crate::engine::ResumeState::None => {
                if !crate::engine::has_sidecar(part_path) {
                    // Same as `run_provider_download`: a full-length partial
                    // with no sidecar was written sequentially (a small share
                    // file), so the bytes are whole and only the rename was
                    // lost. Renaming avoids re-fetching it on resume.
                    tokio::fs::rename(part_path, final_path).await?;
                    done.store(size, Ordering::Relaxed);
                    return Ok(());
                }
                start = 0;
            }
        }
    }
    if size > 0 && start > size {
        // A partial longer than the file cannot be a prefix of it. Truncating to
        // `size` would keep the wrong bytes, so start over.
        let _ = tokio::fs::remove_file(part_path).await;
        done.store(0, Ordering::Relaxed);
    }

    // Share files get the same segmented engine as ordinary ones: the link is
    // re-minted per segment, which is exactly what a multi-connection download
    // needs anyway. Falls through to one stream when the drive cannot do ranges.
    if start == 0 && size > 0 {
        let qualified = format!("{}:{}", share.provider, fid);
        let provider = provider_of(&qualified);
        let source = crate::engine::source::share_source(
            Arc::clone(drive),
            share.clone(),
            fid.to_string(),
            part_path.display().to_string(),
        );
        let segmented = crate::engine::download_with_stats(
            Arc::clone(drive),
            Arc::clone(&source),
            provider,
            part_path,
            size,
            Arc::clone(&done),
            // Share downloads report progress from zero, like the single-stream
            // path below does.
            0,
            token.clone(),
            stats,
            cap,
        )
        .await;
        match segmented {
            Ok(true) => {
                let written = tokio::fs::metadata(part_path)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                if written != size {
                    return Err(AppError::new(format!(
                        "下载不完整：已下载 {written} / {size} 字节"
                    )));
                }
                tokio::fs::rename(part_path, final_path).await?;
                done.store(size, Ordering::Relaxed);
                return Ok(());
            }
            Err(err) => {
                // Do not fall through to the single stream: it opens the file
                // with `File::create`, truncating a file the engine had
                // preallocated to full length, while the sidecar still claims
                // segments that are now zero-filled — a later resume would
                // trust that plan and hand back a file of the right length with
                // holes in it. Returning the error lets the caller's retry loop
                // re-enter the engine, which resumes from the sidecar. The
                // temporary copy a drive may have made to serve the link is not
                // reusable either way.
                source.cleanup().await;
                return Err(err);
            }
            // The drive cannot do ranges: one stream, exactly as before. The
            // engine may have minted a link before giving up, and on a drive
            // that copies a share file into the user's drive to make it
            // downloadable that copy has to go now — the single-stream path
            // below mints its own.
            Ok(false) => {
                source.cleanup().await;
            }
        }
    }

    // Download urls are short lived on every drive, so mint one per attempt and
    // retry once with a brand new link when the CDN rejects the old one.
    let mut attempt = 0;
    let mut cleanup: Option<String> = None;
    let written = loop {
        let link = drive.share_link(share, fid).await?;
        if token.is_cancelled() {
            return Err(AppError::new("已取消"));
        }
        if link.size > 0 {
            size = link.size;
        }
        if link.cleanup_fid.is_some() {
            cleanup = link.cleanup_fid.clone();
        }
        match crate::share::stream_to_file(&link.url, &link.headers, part_path, done.clone(), &token)
            .await
        {
            Ok(written) => break written,
            Err(err) if attempt == 0 && crate::share::is_link_expired(&err) => {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            }
            Err(err) => return Err(err),
        }
    };

    let total = size;
    if total > 0 && written != total {
        return Err(AppError::new(format!(
            "下载不完整：已下载 {written} / {total} 字节"
        )));
    }
    tokio::fs::rename(part_path, final_path).await?;
    done.store(written, Ordering::Relaxed);
    // Aliyun can only serve a share file after copying it into the user's own
    // drive; the copy has served its purpose now.
    if let Some(copied) = cleanup {
        drive.share_cleanup(&copied).await;
    }
    Ok(())
}

/// Deletes the `.part` a download or an abandoned upload left behind.
///
/// Removing a task in the UI is also the "clean up after me" gesture: a failed
/// download keeps its partial file so it can resume, and once the record is
/// gone the partial has no owner any more.
async fn discard_partial(task: &TransferTask) {
    let Some(part) = task.part_path.as_deref().filter(|p| !p.is_empty()) else {
        return;
    };
    let path = Path::new(part);
    if path.exists() {
        let _ = tokio::fs::remove_file(path).await;
    }
    // The segmented engine keeps its own plan next to the partial; without the
    // partial it describes nothing.
    crate::engine::discard_progress(path);
}

/// Deletes what a removed task left on disk.
///
/// The partial file always goes (nothing else references it), and with
/// `purge_local` the finished output goes too: a download's file, a folder
/// task's tree, or a cross-drive task's staging directory.
/// Deletes what a removed task left on disk — *only* what this transfer
/// produced. Uploads are skipped here (their `local_path` is the user's own
/// source); their drive-side leftovers are cleaned by `purge_remote`.
async fn purge_local_tree(parent: &TransferTask, children: &[TransferTask]) {
    // Partials always go: nothing else references a `.part`.
    discard_partial(parent).await;
    for child in children {
        discard_partial(child).await;
    }
    if parent.kind == "upload" {
        return;
    }
    let path = PathBuf::from(&parent.local_path);
    // A folder download / cross-drive staging dir lives in a directory created
    // for this task (`unique_path` guarantees it didn't exist before), so
    // removing the whole tree deletes only what this transfer produced —
    // including the root dir itself, which is what used to be left empty.
    if path.is_dir() {
        let _ = tokio::fs::remove_dir_all(&path).await;
        return;
    }
    if path.is_file() {
        let _ = tokio::fs::remove_file(&path).await;
    }
}

/// Removes the files an upload put on the drive. Only called when the user
/// chose to purge, and only for the fids this task actually uploaded: skipped
/// pre-existing files (same name/size, or conflict policy "skip") never got a
/// task record, so their fids are absent here and are safe.
async fn purge_remote(
    providers: Option<&crate::providers::Providers>,
    parent: &TransferTask,
    children: &[TransferTask],
) {
    if parent.kind != "upload" {
        return;
    }
    let Some(providers) = providers else {
        return;
    };
    let mut by_provider: HashMap<crate::providers::ProviderId, Vec<String>> = HashMap::new();
    let mut collect = |fid: &str| {
        if let Ok(id) = crate::providers::EntryId::parse(fid) {
            by_provider.entry(id.provider).or_default().push(id.native);
        }
    };
    if let Some(fid) = &parent.fid {
        collect(fid);
    }
    for child in children {
        if let Some(fid) = &child.fid {
            collect(fid);
        }
    }
    for (provider, natives) in by_provider {
        if natives.is_empty() {
            continue;
        }
        let Ok(drive) = providers.get(provider) else {
            continue;
        };
        // Best-effort: a failed cleanup must not break removing the task row,
        // and the user is told via the log.
        if let Err(err) = drive.delete(&natives).await {
            crate::ylog!("删除已上传文件失败（{provider:?}，{}个）：{err}", natives.len());
        }
    }
}

async fn md5_file(path: &Path) -> AppResult<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// The provider id embedded in a qualified fid (`"quark:abc"` → `"quark"`).
///
/// Falls back to `"unknown"`, which the connection budget maps to its generic
/// profile — a bare id still downloads, just with conservative defaults.
fn provider_of(fid: &str) -> &str {
    match fid.split_once(':') {
        Some((head, _)) if crate::providers::ProviderId::parse(head).is_some() => head,
        _ => "unknown",
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

pub(crate) fn normalize_limit(value: u32) -> u64 {
    u64::from(value.clamp(1, 16))
}

pub fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A listing that finished writing is replayable; a truncated one is not,
    /// or a folder would resume with half its files and call itself complete.
    #[tokio::test]
    async fn folder_listing_replays_only_when_it_ended() {
        let dir = std::env::temp_dir().join(format!("quark-m-{}", now_millis()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("listing.jsonl");
        let file = FolderFile {
            fid: "b".to_string(),
            name: "b.txt".to_string(),
            relative_dir: PathBuf::from("sub"),
            size: 3,
        };
        append_manifest(&path, &file).await;
        let open = read_listing(&path).await.expect("a truncated listing is still readable");
        assert_eq!(open.files.len(), 1);
        assert!(!open.complete, "no end marker yet");

        append_manifest_end(&path).await;
        let listing = read_listing(&path).await.expect("complete listing");
        assert!(listing.complete);
        assert_eq!(listing.files.len(), 1);
        assert_eq!(listing.files[0].name, "b.txt");
        assert_eq!(listing.files[0].relative_dir, PathBuf::from("sub"));
        assert_eq!(listing.files[0].size, 3);

        // A line this version cannot read (written by a newer one) must not be
        // silently skipped: the folder is walked again instead.
        let mut text = tokio::fs::read_to_string(&path).await.unwrap();
        text.push_str("{\"fid\":\"c\",\"name\":\"c.txt\",\"size\":1}\n");
        tokio::fs::write(&path, text).await.unwrap();
        assert!(read_listing(&path).await.is_none(), "a broken line forces a walk");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// The manifest lives in `<store>/folders/<id>.jsonl`. That `folders/`
    /// directory is created lazily on the *first* write, so a fresh install
    /// (where it has never existed) must still persist its listing. Without
    /// this every append failed with ENOENT and was silently swallowed, the
    /// manifest was never saved, and a resume re-walked the whole tree —
    /// which on a drive with thousands of files tripped the rate limit, dropped
    /// subtrees, and made the progress look like it started over.
    #[tokio::test]
    async fn a_missing_manifest_directory_is_created_on_first_write() {
        let dir = std::env::temp_dir().join(format!("yy-manifest-mkdir-{}", now_millis()));
        // Deliberately do NOT create `dir`: the parent is missing, exactly as
        // on a machine that has never written a folder manifest before.
        let path = dir.join("folders").join("abc.jsonl");
        assert!(!path.parent().unwrap().exists());

        let file = FolderFile {
            fid: "b".to_string(),
            name: "b.txt".to_string(),
            relative_dir: PathBuf::new(),
            size: 3,
        };
        append_manifest(&path, &file).await;
        append_manifest_end(&path).await;

        assert!(path.exists(), "the manifest directory must be created");
        let listing = read_listing(&path).await.expect("the written listing reads back");
        assert!(listing.complete);
        assert_eq!(listing.files.len(), 1);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// Minimal drive: a fixed tree, so the folder walk can be tested without a
    /// network or an `AppHandle`.
    struct FakeDrive {
        tree: std::collections::HashMap<String, Vec<(&'static str, &'static str, bool, u64)>>,
        /// How many listings the drive was asked for, so a test can prove a
        /// resumed folder does not walk the tree again.
        calls: std::sync::atomic::AtomicUsize,
    }

    impl FakeDrive {
        fn new() -> Self {
            let mut tree = std::collections::HashMap::new();
            // (native id, name, is_dir, size)
            tree.insert(
                "0".to_string(),
                vec![("a", "a.txt", false, 5), ("sub", "sub", true, 0)],
            );
            tree.insert("sub".to_string(), vec![("b", "b.txt", false, 3)]);
            Self {
                tree,
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl DriveProvider for FakeDrive {
        fn id(&self) -> crate::providers::ProviderId {
            crate::providers::ProviderId::Quark
        }
        fn capabilities(&self) -> crate::providers::Capabilities {
            crate::providers::Capabilities::BASIC
        }
        async fn auth_state(&self) -> crate::providers::AuthState {
            crate::providers::AuthState {
                provider: crate::providers::ProviderId::Quark,
                authenticated: true,
                source: "file".to_string(),
                masked: None,
                credential_path: String::new(),
                nickname: None,
                avatar: None,
                capabilities: crate::providers::Capabilities::BASIC,
            }
        }
        async fn logout(&self) -> AppResult<()> {
            Ok(())
        }
        async fn account(&self) -> AppResult<Option<crate::share::AccountInfo>> {
            Ok(None)
        }
        async fn list(&self, dir: &str) -> AppResult<crate::providers::DirListing> {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let native = crate::providers::native_of(dir);
            let rows = self.tree.get(&native).cloned().unwrap_or_default();
            let entries = rows
                .into_iter()
                .map(|(fid, name, is_dir, size)| crate::providers::EntryDto {
                    fid: crate::providers::qualify(crate::providers::ProviderId::Quark, fid),
                    name: name.to_string(),
                    pdir_fid: dir.to_string(),
                    size,
                    is_dir,
                    format_type: String::new(),
                    updated_at: 0,
                    created_at: 0,
                    ext: crate::providers::EntryDto::ext_of(name),
                    provider: "quark".to_string(),
                    thumb: None,
                })
                .collect();
            Ok(crate::providers::DirListing {
                pdir_fid: dir.to_string(),
                entries,
                total: 0,
            })
        }
        async fn resolve_path(&self, _dir: &str) -> AppResult<Vec<crate::providers::PathNode>> {
            Ok(Vec::new())
        }
        async fn make_dir(&self, _parent: &str, _name: &str) -> AppResult<String> {
            Err(AppError::new("不支持"))
        }
        async fn rename(&self, _fid: &str, _name: &str) -> AppResult<()> {
            Ok(())
        }
        async fn delete(&self, _fids: &[String]) -> AppResult<()> {
            Ok(())
        }
        async fn transfer_entries(
            &self,
            _fids: &[String],
            _to: &str,
            _copy: bool,
        ) -> AppResult<usize> {
            Ok(0)
        }
        async fn search(
            &self,
            _dir: &str,
            _keyword: &str,
            _limit: u32,
        ) -> AppResult<Vec<crate::providers::SearchHit>> {
            Ok(Vec::new())
        }
        async fn open_download(&self, _fid: &str, _start: u64) -> AppResult<DownloadHandle> {
            Err(AppError::new("不需要真的下载"))
        }
        async fn upload(
            &self,
            _local: &Path,
            _parent: &str,
            _name: &str,
            _sink: Arc<dyn UploadSink>,
            _token: CancellationToken,
        ) -> AppResult<Option<String>> {
            Err(AppError::new("不支持"))
        }
    }

    /// The files a paused folder left half-written are the ones that must be
    /// picked up first, wherever they sit in the tree.
    #[tokio::test]
    async fn pending_partials_finds_partials_in_subdirectories() {
        let root = std::env::temp_dir().join(format!("yy-partials-{}", std::process::id()));
        let sub = root.join("a/b");
        tokio::fs::create_dir_all(&sub).await.unwrap();
        tokio::fs::write(root.join("one.mp4.part"), b"x").await.unwrap();
        tokio::fs::write(sub.join("two.mp4.part"), b"x").await.unwrap();
        tokio::fs::write(sub.join("three.mp4"), b"done").await.unwrap();
        let keys = pending_partials(&root).await;
        tokio::fs::remove_dir_all(&root).await.unwrap();
        assert!(keys.contains(&file_key(Path::new(""), "one.mp4")));
        assert!(keys.contains(&file_key(Path::new("a/b"), "two.mp4")));
        assert!(!keys.iter().any(|k| k.contains("three")));
    }

    /// Pausing and resuming a file must not add its bytes twice: the user saw
    /// "已下载" jump by hundreds of MB every time they hit continue.
    #[test]
    fn folder_bytes_never_double_counts_a_resumed_file() {
        let mut stored = std::collections::HashMap::new();
        stored.insert("a.mp4".to_string(), 70_000_000u64);
        stored.insert("b.mp4".to_string(), 5_000_000u64);
        // "a" is running again from 70 MB; "b" finished at its full size.
        let live = vec![("a.mp4".to_string(), 70_000_000u64), ("b.mp4".to_string(), 10_000_000u64)];
        assert_eq!(folder_bytes(&stored, &live), 80_000_000);
        // Fresh progress from a restarted download counts once, as a delta.
        let live = vec![("a.mp4".to_string(), 12_000_000u64)];
        assert_eq!(folder_bytes(&stored, &live), 75_000_000);
        // Nothing running: the settled numbers stand.
        assert_eq!(folder_bytes(&stored, &[]), 75_000_000);
    }

    /// A directory the sidecar already recorded is walked from memory: the
    /// drive must not be asked for it again, which is what kept a resumed
    /// folder from tripping the provider's rate limit.
    #[tokio::test]
    async fn folder_walk_reuses_cached_listings() {
        let drive = Arc::new(FakeDrive::new());
        let as_trait: Arc<dyn DriveProvider> = drive.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let mut cache = std::collections::HashMap::new();
        cache.insert(
            "0".to_string(),
            // Only directories are cached: a listing's files live in the
            // sidecar's file records, which are replayed separately.
            vec![SubDir {
                fid: "sub".to_string(),
                name: "sub".to_string(),
            }],
        );
        walk_folder(
            as_trait,
            "0".to_string(),
            PathBuf::new(),
            tx,
            CancellationToken::new(),
            cache,
            None,
        )
        .await;
        let mut names = Vec::new();
        while let Some(file) = rx.recv().await {
            names.push(file.name);
        }
        names.sort();
        // Root came from the cache, so only its child directory was listed.
        assert_eq!(names, vec!["b.txt".to_string()]);
        assert_eq!(drive.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// The walk must flatten a tree into files with their paths inside the
    /// folder, because that is what the children are told to create on disk.
    #[tokio::test]
    async fn folder_walk_flattens_the_tree_with_relative_paths() {
        let drive: Arc<dyn DriveProvider> = Arc::new(FakeDrive::new());
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        walk_folder(
            drive,
            "0".to_string(),
            PathBuf::new(),
            tx,
            CancellationToken::new(),
            std::collections::HashMap::new(),
            None,
        )
        .await;

        let mut found: Vec<(String, String, u64)> = Vec::new();
        while let Some(file) = rx.recv().await {
            found.push((
                file.relative_dir.to_string_lossy().to_string(),
                file.name,
                file.size,
            ));
        }
        found.sort();
        assert_eq!(
            found,
            vec![
                (String::new(), "a.txt".to_string(), 5),
                ("sub".to_string(), "b.txt".to_string(), 3),
            ]
        );
    }

    /// A resumed folder skips files that are already on disk at full size, and
    /// does not trust a name-only match with the wrong size.
    #[tokio::test]
    async fn a_file_counts_as_done_only_at_its_final_size() {
        let dir = std::env::temp_dir().join(format!("quark-f-{}", now_millis()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("a.txt");
        tokio::fs::write(&path, b"12345").await.unwrap();
        assert!(file_complete(&path, 5).await);
        assert!(!file_complete(&path, 6).await);
        assert!(!file_complete(&dir.join("missing.txt"), 0).await);
        // Size-less listings still count an existing file as done.
        assert!(file_complete(&path, 0).await);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    fn sample(id: &str, status: &str, part: Option<&str>) -> TransferTask {
        TransferTask {
            id: id.to_string(),
            kind: "download".to_string(),
            name: "跨界对决.zip".to_string(),
            fid: Some("fid-1".to_string()),
            local_path: "/tmp/跨界对决.zip".to_string(),
            remote_dir_fid: None,
            size: 1000,
            transferred: 400,
            speed: 0.0,
            status: status.to_string(),
            error: None,
            created_at: 1,
            updated_at: 1,
            rapid: false,
            prepared: 0,
            connections: 0,
            segments: 0,
            segments_done: 0,
            part_path: part.map(|p| p.to_string()),
            share: None,
            provider: "quark".to_string(),
            cross: None,
            parent: None,
            hidden: false,
            listing: false,
            children_total: 0,
            children_done: 0,
            children_failed: 0,
            attempts: 0,
            retry_at: None,
            pinned: false,
            limit_kbps: None,
            folder: None,
            upload_dir: None,
        }
    }

    /// An interrupted download must come back as a paused, resumable record —
    /// not disappear while its `.part` keeps sitting on disk.
    #[tokio::test]
    async fn unfinished_tasks_survive_a_restart_as_paused() {
        let dir = std::env::temp_dir().join(format!("quark-t-{}", now_millis()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let part = dir.join("跨界对决.zip.part");
        tokio::fs::write(&part, vec![0u8; 400]).await.unwrap();
        let store = dir.join("transfers.json");

        let manager = TransferManager::new(3, 3, Some(store.clone()));
        let task = sample("t1", "running", Some(part.to_str().unwrap()));
        manager.insert(task.clone()).await;
        manager.persist().await;

        // A fresh manager, as after a restart.
        let restored_manager = TransferManager::new(3, 3, Some(store));
        let saved = tokio::fs::read_to_string(dir.join("transfers.json")).await.unwrap();
        assert!(saved.contains("\"running\""), "running jobs are persisted too");

        let parsed: Vec<TransferTask> = serde_json::from_str(&saved).unwrap();
        assert_eq!(parsed.len(), 1);
        // `restore` needs an AppHandle to emit, so check the transformation the
        // code applies to unfinished entries.
        let mut restored = parsed[0].clone();
        if !matches!(restored.status.as_str(), "done" | "failed" | "canceled") {
            restored.status = "paused".to_string();
            let meta = tokio::fs::metadata(restored.part_path.as_deref().unwrap())
                .await
                .unwrap();
            restored.transferred = meta.len();
        }
        assert_eq!(restored.status, "paused");
        assert_eq!(restored.transferred, 400);
        assert!(restored_manager.list().await.is_empty());
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// Pausing must keep both the record and the partial file; deleting either
    /// one is what made an interrupted download unrecoverable.
    #[test]
    fn pausing_keeps_the_partial_file() {
        let dir = std::env::temp_dir().join(format!("quark-p-{}", now_millis()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("a.part");
        std::fs::write(&part, vec![0u8; 10]).unwrap();
        let task = sample("t2", "paused", Some(part.to_str().unwrap()));
        // The removal path is the only thing allowed to delete it.
        assert!(part.exists());
        assert_eq!(task.part_path.as_deref(), Some(part.to_str().unwrap()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `discard_partial` only touches tasks that carry a part path.
    #[tokio::test]
    async fn removing_a_task_deletes_only_its_own_partial_file() {
        let dir = std::env::temp_dir().join(format!("quark-d-{}", now_millis()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let mine = dir.join("mine.part");
        let other = dir.join("other.part");
        tokio::fs::write(&mine, b"x").await.unwrap();
        tokio::fs::write(&other, b"y").await.unwrap();

        discard_partial(&sample("t3", "failed", Some(mine.to_str().unwrap()))).await;
        assert!(!mine.exists(), "the task's partial file is removed");
        assert!(other.exists(), "unrelated files are untouched");
        // No part path at all is a no-op, not a panic.
        discard_partial(&sample("t4", "failed", None)).await;
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A small file (below the segmentation floor) is written sequentially,
    /// so a `.part` at its full length with *no* sidecar is genuinely complete
    /// — the app was killed after the last byte landed but before the rename.
    /// Resuming must rename it into place without fetching another byte.
    ///
    /// The old code read "full length, no plan" as `ResumeState::None` and
    /// treated it like an engine-preallocated sparse file: it set `start = 0`,
    /// which made `write_stream` open the file with `File::create` and truncate
    /// the good bytes. The user saw the bar snap to zero and the same photo
    /// download again — exactly the "续传清零、重复下载" report for a folder of
    /// images (every one of them is below 8 MiB and takes this path).
    #[tokio::test]
    async fn a_finished_small_file_partial_is_renamed_not_refetched() {
        use bytes::Bytes;
        use futures_util::stream;

        struct CountingSeqDrive {
            payload: Vec<u8>,
            fetches: std::sync::atomic::AtomicUsize,
        }
        #[async_trait::async_trait]
        impl DriveProvider for CountingSeqDrive {
            fn id(&self) -> crate::providers::ProviderId {
                crate::providers::ProviderId::Quark
            }
            fn capabilities(&self) -> crate::providers::Capabilities {
                crate::providers::Capabilities::BASIC
            }
            async fn auth_state(&self) -> crate::providers::AuthState {
                unimplemented!()
            }
            async fn logout(&self) -> AppResult<()> {
                Ok(())
            }
            async fn account(&self) -> AppResult<Option<crate::share::AccountInfo>> {
                Ok(None)
            }
            async fn list(&self, _dir: &str) -> AppResult<crate::providers::DirListing> {
                unimplemented!()
            }
            async fn resolve_path(&self, _dir: &str) -> AppResult<Vec<crate::providers::PathNode>> {
                unimplemented!()
            }
            async fn make_dir(&self, _parent: &str, _name: &str) -> AppResult<String> {
                unimplemented!()
            }
            async fn rename(&self, _fid: &str, _name: &str) -> AppResult<()> {
                unimplemented!()
            }
            async fn delete(&self, _fids: &[String]) -> AppResult<()> {
                unimplemented!()
            }
            async fn transfer_entries(
                &self,
                _fids: &[String],
                _to: &str,
                _copy: bool,
            ) -> AppResult<usize> {
                unimplemented!()
            }
            async fn search(
                &self,
                _dir: &str,
                _keyword: &str,
                _limit: u32,
            ) -> AppResult<Vec<crate::providers::SearchHit>> {
                unimplemented!()
            }
            async fn open_download(&self, _fid: &str, start: u64) -> AppResult<DownloadHandle> {
                self.fetches
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let tail = self.payload[start as usize..].to_vec();
                let body = stream::once(async move { Ok(Bytes::from(tail)) });
                Ok(DownloadHandle {
                    size: self.payload.len() as u64,
                    md5: None,
                    stream: Box::new(Box::pin(body)),
                })
            }
            async fn upload(
                &self,
                _local: &Path,
                _parent: &str,
                _name: &str,
                _sink: Arc<dyn UploadSink>,
                _token: CancellationToken,
            ) -> AppResult<Option<String>> {
                unimplemented!()
            }
        }

        let dir = std::env::temp_dir().join(format!("yy-small-resume-{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let part = dir.join("photo.jpg.part");
        let final_path = dir.join("photo.jpg");

        // 64 KB: well under MIN_SEGMENTED, so it takes the single-stream path
        // and the engine never writes a sidecar for it.
        let payload: Vec<u8> = (0u32..64 * 1024).map(|i| (i % 251) as u8).collect();
        let size = payload.len() as u64;
        // Simulate a crash after the bytes were written but before the rename:
        // the partial is at full length and there is no `.yyparts` sidecar.
        tokio::fs::write(&part, &payload).await.unwrap();
        // No `.yyparts` sidecar: the small-file path never produces one.

        let concrete = Arc::new(CountingSeqDrive {
            payload: payload.clone(),
            fetches: std::sync::atomic::AtomicUsize::new(0),
        });
        let drive: Arc<dyn DriveProvider> = concrete.clone();
        let done = Arc::new(AtomicU64::new(0));
        run_provider_download_for_test(
            &drive,
            "fid",
            &part,
            &final_path,
            size,
            Arc::clone(&done),
            CancellationToken::new(),
        )
        .await
        .expect("resume of a finished partial must succeed");

        assert_eq!(
            concrete.fetches.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a complete partial must not be re-fetched"
        );
        assert!(!part.exists(), "the partial must be renamed away");
        assert!(final_path.exists(), "the file must land at its final name");
        let got = tokio::fs::read(&final_path).await.unwrap();
        assert_eq!(got, payload, "the final file must keep the bytes that were already on disk");
        assert_eq!(done.load(Ordering::Relaxed), size);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
#[cfg(test)]
mod throttle_tests {
    use super::*;

    /// One test on purpose: the cap is a process-wide static, so two tests
    /// running in parallel would reset each other's value mid-wait.
    #[tokio::test]
    async fn the_cap_only_delays_bytes_that_are_ahead_of_schedule() {
        set_speed_limit(0);
        let started = Instant::now();
        throttle(started, 64 * 1024 * 1024).await;
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "unlimited must not wait"
        );

        // 256 KiB at 10 MiB/s is ~25ms of budget; asking for all of it at once
        // means sleeping almost the whole 25ms.
        set_speed_limit(10 * 1024);
        let started = Instant::now();
        throttle(started, 256 * 1024).await;
        let elapsed = started.elapsed();
        set_speed_limit(0);
        assert!(
            elapsed >= Duration::from_millis(15),
            "expected a wait, got {elapsed:?}"
        );
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn retries_only_transient_failures() {
        // Connection-level trouble is worth another attempt.
        for msg in [
            "error sending request: operation timed out",
            "connection reset by peer",
            "下载不完整：已下载 120 / 300 字节",
            "HTTP 502 Bad Gateway",
            "unexpected eof",
            "temporary failure in name resolution",
        ] {
            assert!(is_retryable(&AppError::new(msg)), "should retry: {msg}");
        }
        // Server verdicts are final.
        for msg in [
            "登录状态已失效，请重新设置 Cookie",
            "文件校验失败（MD5 不一致），已删除临时文件",
            "分享链接不存在或已被取消",
            "写入磁盘失败：磁盘空间不足",
            "没有权限访问目标目录",
            "服务器不支持分段下载",
            // A dead session: retrying it is what turned an expired login into
            // a progress bar that never moved.
            "天翼云盘：登录超时，请重新登录。（990001）",
            "115 网盘：登录超时，请重新登录。",
            "139 登录已过期，请重新登录",
            "阿里云盘：登录状态已失效，请重新设置 Cookie",
            "123 网盘：cookie token is empty",
        ] {
            assert!(!is_retryable(&AppError::new(msg)), "must not retry: {msg}");
        }
        // A segmented attempt that gave up is resumable, not terminal.
        for msg in [
            "分段下载失败：3 个分段缺失（已下载 900 / 1000 字节）",
            "下载链接已失效",
            "连接过慢（1024 B/s），已换新连接",
        ] {
            assert!(is_retryable(&AppError::new(msg)), "should retry: {msg}");
        }
    }

    #[test]
    fn the_queue_backs_off_and_then_stops_growing() {
        assert_eq!(retry_delay(1), 5_000);
        assert_eq!(retry_delay(2), 15_000);
        assert_eq!(retry_delay(3), 45_000);
        assert_eq!(retry_delay(9), 120_000);
        assert_eq!(retry_delay(200), 120_000);
    }

    #[test]
    fn a_refused_file_type_is_never_retried() {
        assert!(retryable("115 网盘：连接被重置（connection reset）"));
        assert!(retryable("服务器返回 503"));
        assert!(!retryable("云盘不允许上传此类文件（.sh）"));
        assert!(!retryable("没有权限"));
    }

    #[test]
    fn a_single_file_upload_is_not_resumable() {
        let mut task = TransferTask {
            id: "t1".into(),
            kind: "upload".into(),
            name: "a.bin".into(),
            fid: None,
            local_path: "/tmp/a.bin".into(),
            remote_dir_fid: Some("0".into()),
            size: 10,
            transferred: 0,
            speed: 0.0,
            status: "failed".into(),
            error: None,
            attempts: 0,
            retry_at: None,
            pinned: false,
            limit_kbps: None,
            created_at: 0,
            updated_at: 0,
            rapid: false,
            prepared: 0,
            connections: 0,
            segments: 0,
            segments_done: 0,
            part_path: None,
            share: None,
            provider: "quark".into(),
            cross: None,
            parent: None,
            hidden: false,
            listing: false,
            children_total: 0,
            children_done: 0,
            children_failed: 0,
            folder: None,
            upload_dir: None,
        };
        assert!(
            !resumable_kind(&task),
            "a plain upload restarts, it does not resume"
        );
        task.kind = "folder".into();
        assert!(resumable_kind(&task));
        task.kind = "download".into();
        assert!(resumable_kind(&task));
    }
}
// ---------------------------------------------------------------------------
// Live concurrency probe (ignored by default; it talks to a real account).
//
//   cargo test --lib live_concurrency_probe -- --ignored --nocapture
//
// Everything happens inside one throwaway folder named `yunyu-probe-cc-<pid>`
// that is deleted again at the end; the user's own data is never touched.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod live_concurrency_probe {
    use super::*;
    use crate::config::AppPaths;
    use crate::providers::{qualify, Cloud189Provider, CounterSink, DriveProvider, ProviderId, UploadSink};
    use std::collections::{HashMap, HashSet};
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::{Duration, Instant};
    use tokio_util::sync::CancellationToken;

    const PROVIDER: &str = "cloud189";
    const BIG_COUNT: usize = 6;
    const BIG_SIZE: u64 = 30 * 1024 * 1024;
    const SMALL_COUNT: usize = 200;
    const SMALL_SIZE: u64 = 2048;
    const MAX_ATTEMPTS: u32 = 4;
    const ROUND_TIMEOUT: Duration = Duration::from_secs(600);
    const FOLDER_TIMEOUT: Duration = Duration::from_secs(900);
    const PAUSE_TIMEOUT: Duration = Duration::from_secs(600);

    fn big_name(i: usize) -> String {
        format!("big{i}.bin")
    }

    fn small_name(i: usize) -> String {
        format!("f{i:03}.bin")
    }

    fn big_byte(offset: u64) -> u8 {
        (offset % 251) as u8
    }

    fn small_byte(file: usize, offset: u64) -> u8 {
        ((offset * 31 + file as u64 * 7 + 11) % 251) as u8
    }

    fn is_rate_limited(msg: &str) -> bool {
        let m = msg.to_lowercase();
        ["429", "too many", "rate limit", "限流", "频繁", "请求过快", "稍后再试"]
            .iter()
            .any(|needle| m.contains(needle))
    }

    fn secs(start: Instant) -> f64 {
        start.elapsed().as_secs_f64()
    }

    // ------------------------------------------------------------- probe ---

    struct Probe {
        drive: Arc<dyn DriveProvider>,
        root: PathBuf,
        remote_fid: std::sync::Mutex<Option<String>>,
        errors: std::sync::Mutex<Vec<String>>,
        rate_hits: AtomicU64,
    }

    impl Probe {
        fn new(drive: Arc<dyn DriveProvider>, root: PathBuf) -> Self {
            Self {
                drive,
                root,
                remote_fid: std::sync::Mutex::new(None),
                errors: std::sync::Mutex::new(Vec::new()),
                rate_hits: AtomicU64::new(0),
            }
        }

        fn note(&self, line: impl std::fmt::Display) {
            println!("[probe] {line}");
        }

        fn error(&self, phase: &str, msg: impl std::fmt::Display) {
            let text = format!("{phase}: {msg}");
            if is_rate_limited(&text) {
                self.rate_hits.fetch_add(1, Ordering::Relaxed);
            }
            println!("[probe][error] {text}");
            self.errors.lock().unwrap().push(text);
        }

        fn error_count(&self) -> usize {
            self.errors.lock().unwrap().len()
        }

        /// Last-resort cleanup: a panic still leaves the drive as it was found.
        fn cleanup_blocking(&self) {
            let fid = self.remote_fid.lock().unwrap().take();
            if let Some(fid) = fid {
                let drive = Arc::clone(&self.drive);
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let ok = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt.block_on(async {
                            match tokio::time::timeout(
                                Duration::from_secs(180),
                                drive.delete(std::slice::from_ref(&fid)),
                            )
                            .await
                            {
                                Ok(Ok(())) => true,
                                Ok(Err(e)) => {
                                    eprintln!("[probe][cleanup] delete {fid} failed: {e}");
                                    false
                                }
                                Err(_) => {
                                    eprintln!("[probe][cleanup] delete {fid} timed out");
                                    false
                                }
                            }
                        }),
                        Err(e) => {
                            eprintln!("[probe][cleanup] no runtime: {e}");
                            false
                        }
                    };
                    let _ = tx.send(ok);
                });
                let _ = rx.recv_timeout(Duration::from_secs(200));
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            self.cleanup_blocking();
        }
    }

    /// Deletes a remote tree bottom-up: files first, then their folders.
    async fn delete_tree(probe: &Probe, top: &str) {
        let mut stack = vec![top.to_string()];
        let mut dirs: Vec<String> = Vec::new();
        while let Some(fid) = stack.pop() {
            match probe.drive.list(&fid).await {
                Ok(listing) => {
                    let mut files = Vec::new();
                    for entry in listing.entries {
                        if entry.is_dir {
                            stack.push(entry.fid.clone());
                        } else {
                            files.push(entry.fid.clone());
                        }
                    }
                    for chunk in files.chunks(50) {
                        if let Err(e) = probe.drive.delete(chunk).await {
                            probe.error("cleanup-file", e);
                        }
                    }
                    dirs.push(fid);
                }
                Err(e) => {
                    probe.error("cleanup-list", format!("{fid}: {e}"));
                    dirs.push(fid);
                }
            }
        }
        // Deepest first: `dirs` was filled top-down.
        for dir in dirs.iter().rev() {
            if let Err(e) = probe.drive.delete(std::slice::from_ref(dir)).await {
                probe.error("cleanup-dir", format!("{dir}: {e}"));
            }
        }
    }

    // -------------------------------------------------------- local files ---

    fn write_big_template(path: &Path) -> std::io::Result<()> {
        let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
        let mut buf = vec![0u8; 1024 * 1024];
        let mut off = 0u64;
        while off < BIG_SIZE {
            let n = ((BIG_SIZE - off) as usize).min(buf.len());
            for (i, slot) in buf[..n].iter_mut().enumerate() {
                *slot = big_byte(off + i as u64);
            }
            out.write_all(&buf[..n])?;
            off += n as u64;
        }
        out.flush()
    }

    fn write_small_file(path: &Path, file: usize) -> std::io::Result<()> {
        let mut payload = vec![0u8; SMALL_SIZE as usize];
        for (i, slot) in payload.iter_mut().enumerate() {
            *slot = small_byte(file, i as u64);
        }
        std::fs::write(path, payload)
    }

    fn verify_big_sync(path: &Path, size: u64) -> Result<(), String> {
        let meta = std::fs::metadata(path).map_err(|e| format!("metadata: {e}"))?;
        if meta.len() != size {
            return Err(format!("length {} != {size}", meta.len()));
        }
        let mut file = std::fs::File::open(path).map_err(|e| format!("open: {e}"))?;
        let mut buf = vec![0u8; 1024 * 1024];
        let mut off = 0u64;
        loop {
            let n = file.read(&mut buf).map_err(|e| format!("read: {e}"))?;
            if n == 0 {
                break;
            }
            for (i, byte) in buf[..n].iter().enumerate() {
                let at = off + i as u64;
                if *byte != big_byte(at) {
                    return Err(format!("byte {at} = {byte} != {}", big_byte(at)));
                }
            }
            off += n as u64;
        }
        if off != size {
            return Err(format!("read {off} != {size}"));
        }
        Ok(())
    }

    fn verify_small_sync(path: &Path, file: usize) -> Result<(), String> {
        let data = std::fs::read(path).map_err(|e| format!("read: {e}"))?;
        if data.len() != SMALL_SIZE as usize {
            return Err(format!("length {} != {SMALL_SIZE}", data.len()));
        }
        for (i, byte) in data.iter().enumerate() {
            if *byte != small_byte(file, i as u64) {
                return Err(format!("byte {i} = {byte} != {}", small_byte(file, i as u64)));
            }
        }
        Ok(())
    }

    async fn verify_big(path: PathBuf, size: u64) -> Result<(), String> {
        tokio::task::spawn_blocking(move || verify_big_sync(&path, size))
            .await
            .map_err(|e| format!("join: {e}"))?
    }

    fn verify_small_dir_sync(dir: &Path) -> (usize, Vec<String>) {
        let mut ok = 0usize;
        let mut problems = Vec::new();
        for file in 0..SMALL_COUNT {
            let name = small_name(file);
            match verify_small_sync(&dir.join(&name), file) {
                Ok(()) => ok += 1,
                Err(e) => problems.push(format!("{name}: {e}")),
            }
        }
        (ok, problems)
    }

    async fn upload_with_retry(
        probe: &Probe,
        local: &Path,
        parent: &str,
        name: &str,
        attempts: u32,
    ) -> Result<String, String> {
        let mut last = String::from("not attempted");
        for attempt in 1..=attempts {
            let counter = Arc::new(AtomicU64::new(0));
            let sink: Arc<dyn UploadSink> = Arc::new(CounterSink::new(counter));
            match probe
                .drive
                .upload(local, parent, name, sink, CancellationToken::new())
                .await
            {
                Ok(Some(id)) => return Ok(id),
                Ok(None) => last = "provider reported no id".to_string(),
                Err(e) => {
                    last = e.to_string();
                    probe.error("upload", format!("{name}: {e}"));
                }
            }
            if attempt < attempts {
                tokio::time::sleep(Duration::from_secs(2 * u64::from(attempt))).await;
            }
        }
        Err(last)
    }

    // ----------------------------------------------------------- sampler ---

    /// Samples the raw `done` counters (never clamped) and the engine's
    /// connection counters while a round runs.
    struct Sampler {
        stop: AtomicBool,
        dones: Vec<Arc<AtomicU64>>,
        stats: Vec<Arc<crate::engine::Stats>>,
        peak_done: Vec<AtomicU64>,
        max_conn_sum: AtomicU64,
        max_conn_file: AtomicU64,
        inflight: AtomicU64,
        max_inflight: AtomicU64,
        samples: AtomicU64,
    }

    impl Sampler {
        fn new(dones: Vec<Arc<AtomicU64>>, stats: Vec<Arc<crate::engine::Stats>>) -> Arc<Self> {
            let peak_done = dones.iter().map(|_| AtomicU64::new(0)).collect();
            Arc::new(Self {
                stop: AtomicBool::new(false),
                dones,
                stats,
                peak_done,
                max_conn_sum: AtomicU64::new(0),
                max_conn_file: AtomicU64::new(0),
                inflight: AtomicU64::new(0),
                max_inflight: AtomicU64::new(0),
                samples: AtomicU64::new(0),
            })
        }

        fn spawn(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
            let me = Arc::clone(self);
            tokio::spawn(async move {
                while !me.stop.load(Ordering::Relaxed) {
                    let mut sum = 0u64;
                    for (i, done) in me.dones.iter().enumerate() {
                        let v = done.load(Ordering::Relaxed);
                        me.peak_done[i].fetch_max(v, Ordering::Relaxed);
                        let c = me.stats.get(i).map(|s| s.connections()).unwrap_or(0);
                        sum += c;
                        me.max_conn_file.fetch_max(c, Ordering::Relaxed);
                    }
                    me.max_conn_sum.fetch_max(sum, Ordering::Relaxed);
                    me.max_inflight
                        .fetch_max(me.inflight.load(Ordering::Relaxed), Ordering::Relaxed);
                    me.samples.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
        }
    }

    // -------------------------------------------------------- part b data ---

    struct FileOutcome {
        attempts: u32,
        error: Option<String>,
        final_done: u64,
    }

    struct RoundOutcome {
        limit: u32,
        elapsed_s: f64,
        peaks: Vec<u64>,
        overflow: Vec<String>,
        final_dones: Vec<u64>,
        verified: usize,
        mismatches: Vec<String>,
        errors: Vec<String>,
        attempts_total: u32,
        max_conn_sum: u64,
        max_conn_file: u64,
        max_inflight: u64,
    }

    async fn raw_round(
        probe: &Probe,
        manager: &Arc<TransferManager>,
        files: &[(String, String, u64)],
        limit: u32,
    ) -> RoundOutcome {
        let dir = probe.root.join(format!("dl-limit{limit}"));
        tokio::fs::create_dir_all(&dir).await.expect("mkdir round");
        manager.set_limit(limit);
        let started = Instant::now();

        let mut dones = Vec::new();
        let mut stats = Vec::new();
        for _ in files {
            dones.push(Arc::new(AtomicU64::new(0)));
            stats.push(Arc::new(crate::engine::Stats::default()));
        }
        let sampler = Sampler::new(dones.clone(), stats.clone());
        let sampler_task = sampler.spawn();
        let mut tokens = Vec::new();
        let mut handles = Vec::new();
        for (i, (fid, name, size)) in files.iter().enumerate() {
            let done = Arc::clone(&dones[i]);
            let stat = Arc::clone(&stats[i]);
            let sampler = Arc::clone(&sampler);
            let token = CancellationToken::new();
            tokens.push(token.clone());
            let manager = Arc::clone(manager);
            let drive = Arc::clone(&probe.drive);
            let fid = fid.clone();
            let name = name.clone();
            let size = *size;
            let dir = dir.clone();
            handles.push(tokio::spawn(async move {
                let slot = match manager.acquire(&token, "probe").await {
                    Some(slot) => slot,
                    None => {
                        return FileOutcome {
                            attempts: 0,
                            error: Some("acquire cancelled".into()),
                            final_done: 0,
                        }
                    }
                };
                sampler.inflight.fetch_add(1, Ordering::Relaxed);
                let part = dir.join(format!("{name}.part"));
                let final_path = dir.join(&name);
                let mut attempts = 0u32;
                let outcome = loop {
                    attempts += 1;
                    let result = run_provider_download(
                        &drive,
                        &fid,
                        &part,
                        &final_path,
                        size,
                        Arc::clone(&done),
                        token.clone(),
                        0,
                        Some(Arc::clone(&stat)),
                        None,
                    )
                    .await;
                    match result {
                        Ok(()) => break Ok(()),
                        Err(e) => {
                            if attempts < MAX_ATTEMPTS && is_retryable(&e) {
                                tokio::time::sleep(Duration::from_secs(3 * u64::from(attempts)))
                                    .await;
                                continue;
                            }
                            break Err(e.to_string());
                        }
                    }
                };
                drop(slot);
                sampler.inflight.fetch_sub(1, Ordering::Relaxed);
                FileOutcome {
                    attempts,
                    error: outcome.err(),
                    final_done: done.load(Ordering::Relaxed),
                }
            }));
        }

        let joined =
            tokio::time::timeout(ROUND_TIMEOUT, futures_util::future::join_all(handles)).await;
        if joined.is_err() {
            // Do not leave orphan downloads writing into a directory that is
            // about to be deleted: cancel them and give them a moment to exit.
            for token in &tokens {
                token.cancel();
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        sampler.stop.store(true, Ordering::Relaxed);
        let _ = sampler_task.await;

        let mut outcome = RoundOutcome {
            limit,
            elapsed_s: secs(started),
            peaks: sampler
                .peak_done
                .iter()
                .map(|p| p.load(Ordering::Relaxed))
                .collect(),
            overflow: Vec::new(),
            final_dones: Vec::new(),
            verified: 0,
            mismatches: Vec::new(),
            errors: Vec::new(),
            attempts_total: 0,
            max_conn_sum: sampler.max_conn_sum.load(Ordering::Relaxed),
            max_conn_file: sampler.max_conn_file.load(Ordering::Relaxed),
            max_inflight: sampler.max_inflight.load(Ordering::Relaxed),
        };

        match joined {
            Err(_) => outcome
                .errors
                .push(format!("round timed out after {}s", ROUND_TIMEOUT.as_secs())),
            Ok(results) => {
                for (i, result) in results.into_iter().enumerate() {
                    match result {
                        Err(e) => outcome.errors.push(format!("task {i}: join error {e}")),
                        Ok(file) => {
                            outcome.attempts_total += file.attempts;
                            outcome.final_dones.push(file.final_done);
                            if let Some(err) = file.error {
                                outcome.errors.push(format!("{}: {err}", files[i].1));
                            }
                        }
                    }
                }
            }
        }

        for (i, (_, name, size)) in files.iter().enumerate() {
            if let Some(peak) = outcome.peaks.get(i) {
                if *peak > *size {
                    outcome
                        .overflow
                        .push(format!("{name}: peak {peak} > {size}"));
                }
            }
            let path = dir.join(name);
            match verify_big(path.clone(), *size).await {
                Ok(()) => outcome.verified += 1,
                Err(e) => outcome.mismatches.push(format!("{name}: {e}")),
            }
        }

        // Keep the local disk tidy between rounds; the files were verified.
        let _ = tokio::fs::remove_dir_all(&dir).await;
        outcome
    }

    // -------------------------------------------------------- part c data ---

    struct FolderOutcome {
        elapsed_s: f64,
        parent_status: String,
        children_total: u64,
        children_done: u64,
        children_failed: u64,
        parent_transferred: u64,
        parent_size: u64,
        expected_bytes: u64,
        parent_monotonic: bool,
        done_le_total: bool,
        max_live_children: usize,
        distinct_child_ids: usize,
        duplicate_paths: Vec<String>,
        small_verified: usize,
        small_problems: Vec<String>,
        single_verified: usize,
        single_problems: Vec<String>,
        single_errors: Vec<String>,
        timed_out: bool,
        error: Option<String>,
    }

    async fn folder_phase(
        probe: &Probe,
        app: &AppHandle,
        manager: &Arc<TransferManager>,
        small_fid: &str,
        bigs: &[(String, String, u64)],
    ) -> FolderOutcome {
        manager.set_limit(3);
        let folder_dir = probe.root.join("folder-dl");
        let single_dir = probe.root.join("single-dl");
        tokio::fs::create_dir_all(&folder_dir)
            .await
            .expect("mkdir folder dir");
        tokio::fs::create_dir_all(&single_dir)
            .await
            .expect("mkdir single dir");
        let started = Instant::now();
        let expected_bytes = (SMALL_COUNT as u64) * SMALL_SIZE;

        let folder_task = match manager
            .start_folder(
                app.clone(),
                Arc::clone(&probe.drive),
                FolderRef {
                    provider: PROVIDER.to_string(),
                    fid: small_fid.to_string(),
                    name: "small".to_string(),
                },
                folder_dir.clone(),
            )
            .await
        {
            Ok(task) => task,
            Err(e) => {
                return FolderOutcome {
                    elapsed_s: secs(started),
                    parent_status: "not-started".into(),
                    children_total: 0,
                    children_done: 0,
                    children_failed: 0,
                    parent_transferred: 0,
                    parent_size: 0,
                    expected_bytes,
                    parent_monotonic: true,
                    done_le_total: true,
                    max_live_children: 0,
                    distinct_child_ids: 0,
                    duplicate_paths: Vec::new(),
                    small_verified: 0,
                    small_problems: Vec::new(),
                    single_verified: 0,
                    single_problems: Vec::new(),
                    single_errors: Vec::new(),
                    timed_out: false,
                    error: Some(e.to_string()),
                }
            }
        };

        let mut single_ids = Vec::new();
        for (fid, name, size) in bigs.iter().take(3) {
            match manager
                .start_download(
                    app.clone(),
                    DownloadCtx::Provider(Arc::clone(&probe.drive)),
                    DownloadJob {
                        fid: fid.clone(),
                        name: name.clone(),
                        size: *size,
                        dir: single_dir.to_string_lossy().to_string(),
                        share: None,
                        provider: PROVIDER.to_string(),
                        parent: None,
                    },
                )
                .await
            {
                Ok(task) => single_ids.push(task.id),
                Err(e) => probe.error("folder/single-start", e),
            }
        }

        let mut seen_paths: HashMap<String, String> = HashMap::new();
        let mut duplicate_paths: HashSet<String> = HashSet::new();
        let mut distinct_ids: HashSet<String> = HashSet::new();
        let mut max_live_children = 0usize;
        let mut parent_monotonic = true;
        let mut done_le_total = true;
        let mut last_parent_transferred = 0u64;
        let mut timed_out = false;
        let mut parent_status = folder_task.status.clone();
        let mut last_parent = folder_task.clone();

        loop {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let kids = manager.children(&folder_task.id).await;
            max_live_children = max_live_children.max(kids.len());
            for kid in kids {
                distinct_ids.insert(kid.id.clone());
                if let Some(prev) = seen_paths.insert(kid.local_path.clone(), kid.id.clone()) {
                    if prev != kid.id {
                        duplicate_paths.insert(kid.local_path.clone());
                    }
                }
            }

            let list = manager.list().await;
            // Children of a folder task must never surface as rows of their own.
            for row in &list {
                assert!(
                    row.parent.is_none(),
                    "a folder child leaked into the list: {} ({})",
                    row.name,
                    row.id
                );
            }
            if let Some(parent) = list.iter().find(|t| t.id == folder_task.id) {
                if parent.transferred < last_parent_transferred {
                    parent_monotonic = false;
                }
                last_parent_transferred = parent.transferred;
                if parent.children_done > parent.children_total {
                    done_le_total = false;
                }
                parent_status = parent.status.clone();
                last_parent = parent.clone();
            }
            let singles_terminal = single_ids.iter().all(|id| {
                list.iter()
                    .find(|t| &t.id == id)
                    .map(|t| {
                        matches!(
                            t.status.as_str(),
                            "done" | "failed" | "canceled" | "paused"
                        )
                    })
                    .unwrap_or(true)
            });
            if matches!(parent_status.as_str(), "done" | "failed" | "canceled")
                && singles_terminal
            {
                break;
            }
            if started.elapsed() > FOLDER_TIMEOUT {
                timed_out = true;
                break;
            }
        }

        // Stop whatever is still running before reading the files; the outcome
        // above already used the last snapshot of the parent.
        let _ = manager.pause_task(&folder_task.id, app).await;
        for id in &single_ids {
            let _ = manager.pause_task(id, app).await;
        }
        tokio::time::sleep(Duration::from_millis(800)).await;

        let (small_verified, small_problems) =
            tokio::task::spawn_blocking(move || verify_small_dir_sync(&folder_dir))
                .await
                .expect("verify smalls");

        let mut single_verified = 0usize;
        let mut single_problems = Vec::new();
        let mut single_errors = Vec::new();
        let list = manager.list().await;
        for (fid, name, size) in bigs.iter().take(3) {
            let _ = fid;
            let path = single_dir.join(name);
            match verify_big(path, *size).await {
                Ok(()) => single_verified += 1,
                Err(e) => single_problems.push(format!("{name}: {e}")),
            }
            if let Some(task) = list
                .iter()
                .find(|t| t.name == *name && t.kind == "download")
            {
                if task.status != "done" {
                    single_errors.push(format!(
                        "{name}: status {} error {:?}",
                        task.status, task.error
                    ));
                }
            }
        }

        FolderOutcome {
            elapsed_s: secs(started),
            parent_status,
            children_total: last_parent.children_total,
            children_done: last_parent.children_done,
            children_failed: last_parent.children_failed,
            parent_transferred: last_parent.transferred,
            parent_size: last_parent.size,
            expected_bytes,
            parent_monotonic,
            done_le_total,
            max_live_children,
            distinct_child_ids: distinct_ids.len(),
            duplicate_paths: duplicate_paths.into_iter().collect(),
            small_verified,
            small_problems,
            single_verified,
            single_problems,
            single_errors,
            timed_out,
            error: last_parent.error.clone(),
        }
    }

    // -------------------------------------------------------- part d data ---

    struct PauseOutcome {
        elapsed_s: f64,
        paused: Vec<(String, String, u64)>,
        frozen: bool,
        pause_delta: u64,
        max_speed_while_paused: f64,
        final_statuses: Vec<(String, String, Option<String>)>,
        peaks: Vec<(String, u64, u64)>,
        verified: usize,
        problems: Vec<String>,
        timed_out: bool,
    }

    async fn pause_phase(
        probe: &Probe,
        app: &AppHandle,
        manager: &Arc<TransferManager>,
        files: &[(String, String, u64)],
    ) -> PauseOutcome {
        manager.set_limit(3);
        let dir = probe.root.join("pause-dl");
        tokio::fs::create_dir_all(&dir).await.expect("mkdir pause dir");
        let started = Instant::now();

        let mut tasks = Vec::new();
        for (fid, name, size) in files.iter().take(BIG_COUNT) {
            match manager
                .start_download(
                    app.clone(),
                    DownloadCtx::Provider(Arc::clone(&probe.drive)),
                    DownloadJob {
                        fid: fid.clone(),
                        name: name.clone(),
                        size: *size,
                        dir: dir.to_string_lossy().to_string(),
                        share: None,
                        provider: PROVIDER.to_string(),
                        parent: None,
                    },
                )
                .await
            {
                Ok(task) => tasks.push((task.id, name.clone(), *size)),
                Err(e) => probe.error("pause-start", e),
            }
        }
        if tasks.is_empty() {
            return PauseOutcome {
                elapsed_s: secs(started),
                paused: Vec::new(),
                frozen: false,
                pause_delta: 0,
                max_speed_while_paused: 0.0,
                final_statuses: Vec::new(),
                peaks: Vec::new(),
                verified: 0,
                problems: vec!["no task started".into()],
                timed_out: false,
            };
        }

        // Sample transferred continuously: the peak must never pass `size`.
        let mut peaks: HashMap<String, u64> = tasks.iter().map(|(id, _, _)| (id.clone(), 0)).collect();
        let mut over: HashSet<String> = HashSet::new();

        let mut to_pause: Vec<(String, String, u64)> = Vec::new();
        let wait_start = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let list = manager.list().await;
            for task in &list {
                if let Some(peak) = peaks.get_mut(&task.id) {
                    *peak = (*peak).max(task.transferred);
                }
                if task.transferred > task.size && task.size > 0 {
                    over.insert(task.id.clone());
                }
            }
            let mut candidates: Vec<&TransferTask> = list
                .iter()
                .filter(|t| t.status == "running" && t.transferred > 2 * 1024 * 1024)
                .collect();
            candidates.sort_by_key(|t| std::cmp::Reverse(t.transferred));
            for task in candidates {
                if to_pause.len() >= 2 {
                    break;
                }
                if to_pause.iter().any(|(id, _, _)| id == &task.id) {
                    continue;
                }
                match files.iter().find(|(_, name, _)| name == &task.name) {
                    Some((_, name, size)) => {
                        to_pause.push((task.id.clone(), name.clone(), *size));
                    }
                    None => continue,
                }
            }
            if to_pause.len() == 2 || wait_start.elapsed() > Duration::from_secs(120) {
                break;
            }
        }

        for (id, _, _) in &to_pause {
            if let Err(e) = manager.pause_task(id, app).await {
                probe.error("pause", e);
            }
        }
        println!(
            "[probe] paused {} task(s) after {:.1}s",
            to_pause.len(),
            secs(started)
        );

        // Let the in-flight chunks land, then sample a quiet window.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let mut before: HashMap<String, u64> = HashMap::new();
        for (id, _, _) in &to_pause {
            if let Some(task) = manager.list().await.iter().find(|t| &t.id == id) {
                before.insert(id.clone(), task.transferred);
            }
        }
        let mut last = before.clone();
        let mut max_speed_while_paused: f64 = 0.0;
        let mut pause_delta = 0u64;
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let list = manager.list().await;
            for (id, _, _) in &to_pause {
                if let Some(task) = list.iter().find(|t| &t.id == id) {
                    max_speed_while_paused = max_speed_while_paused.max(task.speed);
                    if let Some(prev) = last.get(id).copied() {
                        if task.transferred > prev {
                            pause_delta += task.transferred - prev;
                            last.insert(id.clone(), task.transferred);
                        }
                    }
                    if let Some(peak) = peaks.get_mut(id) {
                        *peak = (*peak).max(task.transferred);
                    }
                }
            }
        }
        let frozen = last == before;

        let mut resume_errors = Vec::new();
        for (id, _, _) in &to_pause {
            match manager
                .retry_download(
                    app.clone(),
                    DownloadCtx::Provider(Arc::clone(&probe.drive)),
                    id,
                )
                .await
            {
                Ok(_) => {}
                Err(e) => resume_errors.push(format!("{id}: {e}")),
            }
        }
        for e in &resume_errors {
            probe.error("resume", e);
        }

        let deadline = Instant::now() + PAUSE_TIMEOUT;
        let mut timed_out = false;
        loop {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let list = manager.list().await;
            for task in &list {
                if let Some(peak) = peaks.get_mut(&task.id) {
                    *peak = (*peak).max(task.transferred);
                }
                if task.transferred > task.size && task.size > 0 {
                    over.insert(task.id.clone());
                }
            }
            let all_done = tasks.iter().all(|(id, _, _)| {
                list.iter()
                    .find(|t| &t.id == id)
                    .map(|t| matches!(t.status.as_str(), "done" | "failed" | "canceled" | "paused"))
                    .unwrap_or(true)
            });
            if all_done {
                break;
            }
            if Instant::now() > deadline {
                timed_out = true;
                break;
            }
        }

        let list = manager.list().await;
        let mut final_statuses = Vec::new();
        for (id, name, _) in &tasks {
            if let Some(task) = list.iter().find(|t| &t.id == id) {
                final_statuses.push((name.clone(), task.status.clone(), task.error.clone()));
            } else {
                final_statuses.push((name.clone(), "missing".into(), None));
            }
        }

        let mut verified = 0usize;
        let mut problems = Vec::new();
        for (_, name, size) in &tasks {
            match verify_big(dir.join(name), *size).await {
                Ok(()) => verified += 1,
                Err(e) => problems.push(format!("{name}: {e}")),
            }
        }
        for id in over {
            problems.push(format!("{id}: transferred > size at some sample"));
        }
        for (name, status, error) in &final_statuses {
            if status != "done" {
                problems.push(format!("{name}: ended as {status} ({error:?})"));
            }
        }

        PauseOutcome {
            elapsed_s: secs(started),
            paused: to_pause,
            frozen,
            pause_delta,
            max_speed_while_paused,
            final_statuses,
            peaks: tasks
                .iter()
                .map(|(id, name, size)| {
                    (
                        name.clone(),
                        peaks.get(id).copied().unwrap_or(0),
                        *size,
                    )
                })
                .collect(),
            verified,
            problems,
            timed_out,
        }
    }

    // -------------------------------------------------------------- test ---

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "live: downloads/uploads against the real cloud189 account; run with --ignored --nocapture"]
    async fn live_concurrency_probe() {
        let app = tauri::Builder::<tauri::Wry>::default()
            .any_thread()
            .build(tauri::generate_context!())
            .expect("build headless tauri app");
        let handle: AppHandle = app.handle().clone();

        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("yunyu-probe-cc-{pid}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("templates")).expect("mkdir probe root");
        let remote_name = format!("yunyu-probe-cc-{pid}");

        let paths = AppPaths::resolve().expect("app paths");
        let drive: Arc<dyn DriveProvider> = Arc::new(
            Cloud189Provider::load(&paths.config_dir).expect("cloud189 credentials"),
        );
        let probe = Probe::new(drive, root.clone());
        probe.note(format!(
            "ENV provider={PROVIDER} big={BIG_COUNT}x{BIG_SIZE} small={SMALL_COUNT}x{SMALL_SIZE} remote={remote_name}"
        ));

        // --- setup: clean a stale folder of ours, then create the tree ----
        let listing = probe.drive.list("0").await.expect("root listing");
        for entry in listing.entries.iter().filter(|e| e.name == remote_name) {
            probe.note(format!("removing stale folder from an earlier run: {}", entry.fid));
            delete_tree(&probe, &entry.fid).await;
        }
        let top = probe
            .drive
            .make_dir("0", &remote_name)
            .await
            .expect("make top folder");
        *probe.remote_fid.lock().unwrap() = Some(top.clone());
        let big_fid = probe.drive.make_dir(&top, "big").await.expect("make big");
        let small_fid = probe
            .drive
            .make_dir(&top, "small")
            .await
            .expect("make small");
        probe.note(format!("remote tree ready: top={top} big={big_fid} small={small_fid}"));

        // --- upload: one 30 MiB template, uploaded under six names --------
        let template = root.join("templates").join("big.bin");
        write_big_template(&template).expect("write big template");
        let upload_started = Instant::now();
        for i in 0..BIG_COUNT {
            let name = big_name(i);
            match upload_with_retry(&probe, &template, &big_fid, &name, 3).await {
                Ok(_) => probe.note(format!("uploaded {name}")),
                Err(e) => probe.error("upload-big", format!("{name}: {e}")),
            }
        }
        probe.note(format!(
            "big uploads took {:.1}s",
            upload_started.elapsed().as_secs_f64()
        ));

        // --- upload: 200 small files, three at a time ---------------------
        let small_local = root.join("templates").join("small");
        std::fs::create_dir_all(&small_local).expect("mkdir small templates");
        let small_started = Instant::now();
        let mut small_upload_errors = 0usize;
        let probe_ref: &Probe = &probe;
        let small_parent: &str = &small_fid;
        for chunk in (0..SMALL_COUNT).collect::<Vec<_>>().chunks(3) {
            let futures = chunk.iter().map(|i| {
                let file = *i;
                let local = small_local.join(small_name(file));
                let name = small_name(file);
                let probe = probe_ref;
                let parent = small_parent;
                async move {
                    write_small_file(&local, file).expect("write small");
                    upload_with_retry(probe, &local, parent, &name, 3).await
                }
            });
            for result in futures_util::future::join_all(futures).await {
                if let Err(e) = result {
                    small_upload_errors += 1;
                    probe.error("upload-small", e);
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        probe.note(format!(
            "small uploads took {:.1}s, errors={small_upload_errors}",
            small_started.elapsed().as_secs_f64()
        ));

        // --- resolve fids and sizes from the drive (not from upload ids) --
        let big_listing = probe.drive.list(&big_fid).await.expect("list big");
        let mut bigs: Vec<(String, String, u64)> = Vec::new();
        for i in 0..BIG_COUNT {
            let name = big_name(i);
            match big_listing.entries.iter().find(|e| e.name == name) {
                Some(entry) => {
                    let fid = qualify(ProviderId::Cloud189, &crate::providers::native_of(&entry.fid));
                    bigs.push((fid, name, entry.size));
                }
                None => probe.error("resolve", format!("missing uploaded file {name}")),
            }
        }
        let small_listing = probe.drive.list(&small_fid).await.expect("list small");
        let small_names: HashSet<&str> = small_listing.entries.iter().map(|e| e.name.as_str()).collect();
        let mut missing_small = 0usize;
        for i in 0..SMALL_COUNT {
            if !small_names.contains(small_name(i).as_str()) {
                missing_small += 1;
            }
        }
        probe.note(format!(
            "remote files: big={} small={} (missing small={missing_small}, duplicates={})",
            bigs.len(),
            small_listing.entries.len(),
            small_listing.entries.len() as i64 - small_names.len() as i64
        ));

        std::fs::create_dir_all(root.join("state")).expect("mkdir state");
        let store = root.join("state").join("transfers.json");
        let manager = TransferManager::new(3, 3, Some(store));

        let mut rounds = Vec::new();
        if bigs.len() == BIG_COUNT {
            for limit in [1u32, 3, 6] {
                println!("[probe] === round limit={limit} ===");
                let round = raw_round(&probe, &manager, &bigs, limit).await;
                for (i, (_, name, size)) in bigs.iter().enumerate() {
                    println!(
                        "[probe] B limit={} file={} size={} peak_done={} final_done={}",
                        round.limit,
                        name,
                        size,
                        round.peaks.get(i).copied().unwrap_or(0),
                        round.final_dones.get(i).copied().unwrap_or(0)
                    );
                }
                println!(
                    "[probe] B limit={} elapsed={:.1}s verified={}/{} mismatches={} overflow={:?} errors={} attempts={} max_conn_sum={} max_conn_file={} max_inflight={}",
                    round.limit,
                    round.elapsed_s,
                    round.verified,
                    bigs.len(),
                    round.mismatches.len(),
                    round.overflow,
                    round.errors.len(),
                    round.attempts_total,
                    round.max_conn_sum,
                    round.max_conn_file,
                    round.max_inflight
                );
                for e in round.errors.iter().take(5) {
                    println!("[probe] B error: {e}");
                }
                rounds.push(round);
            }
        } else {
            probe.error(
                "part-b",
                format!("only {} of {BIG_COUNT} big files uploaded", bigs.len()),
            );
        }

        // --- part e: limit against the per-drive connection budget --------
        for round in &rounds {
            println!(
                "[probe] E limit={} max_inflight={} max_conn_sum={} max_conn_file={} (cloud189 ceiling=128)",
                round.limit, round.max_inflight, round.max_conn_sum, round.max_conn_file
            );
        }

        // --- part c: 200-file folder next to 3 single files ---------------
        let folder_outcome = folder_phase(&probe, &handle, &manager, &small_fid, &bigs).await;
        println!(
            "[probe] C elapsed={:.1}s parent_status={} children={}/{} failed={} parent={}/{} expected={} monotonic={} done<=total={} max_live_children={} distinct_child_ids={} duplicate_paths={} small_verified={}/{} single_verified={}/{} problems={} errors={:?} timeout={}",
            folder_outcome.elapsed_s,
            folder_outcome.parent_status,
            folder_outcome.children_done,
            folder_outcome.children_total,
            folder_outcome.children_failed,
            folder_outcome.parent_transferred,
            folder_outcome.parent_size,
            folder_outcome.expected_bytes,
            folder_outcome.parent_monotonic,
            folder_outcome.done_le_total,
            folder_outcome.max_live_children,
            folder_outcome.distinct_child_ids,
            folder_outcome.duplicate_paths.len(),
            folder_outcome.small_verified,
            SMALL_COUNT,
            folder_outcome.single_verified,
            3,
            folder_outcome.small_problems.len() + folder_outcome.single_problems.len(),
            folder_outcome.single_errors,
            folder_outcome.timed_out
        );
        for problem in folder_outcome
            .small_problems
            .iter()
            .chain(folder_outcome.single_problems.iter())
            .take(5)
        {
            println!("[probe] C problem: {problem}");
        }
        if let Some(err) = &folder_outcome.error {
            println!("[probe] C parent error: {err}");
        }
        for path in folder_outcome.duplicate_paths.iter().take(5) {
            println!("[probe] C duplicate child path: {path}");
        }
        let _ = tokio::fs::remove_dir_all(root.join("folder-dl")).await;
        let _ = tokio::fs::remove_dir_all(root.join("single-dl")).await;

        // --- part d: pause two of six, wait, resume -----------------------
        if bigs.len() == BIG_COUNT {
            let pause_outcome = pause_phase(&probe, &handle, &manager, &bigs).await;
            println!(
                "[probe] D elapsed={:.1}s paused={:?} frozen={} pause_delta={} max_speed_while_paused={:.1} verified={}/{} timeout={}",
                pause_outcome.elapsed_s,
                pause_outcome.paused.iter().map(|(_, n, _)| n.clone()).collect::<Vec<_>>(),
                pause_outcome.frozen,
                pause_outcome.pause_delta,
                pause_outcome.max_speed_while_paused,
                pause_outcome.verified,
                BIG_COUNT,
                pause_outcome.timed_out
            );
            for (name, peak, size) in &pause_outcome.peaks {
                println!("[probe] D peak {name}={peak} size={size}");
            }
            for (name, status, err) in &pause_outcome.final_statuses {
                println!("[probe] D final {name} status={status} error={err:?}");
            }
            for problem in pause_outcome.problems.iter().take(5) {
                println!("[probe] D problem: {problem}");
            }
            let _ = tokio::fs::remove_dir_all(root.join("pause-dl")).await;
        }

        // --- teardown -----------------------------------------------------
        let cleanup_fid = probe.remote_fid.lock().unwrap().clone();
        if let Some(fid) = cleanup_fid {
            delete_tree(&probe, &fid).await;
        }
        let root_listing = probe.drive.list("0").await.expect("final root listing");
        let leftover = root_listing
            .entries
            .iter()
            .filter(|e| e.name == remote_name)
            .count();
        let local_left = root.exists();
        if local_left {
            let _ = std::fs::remove_dir_all(&root);
        }
        if leftover > 0 {
            probe.error("cleanup", format!("{leftover} remote folder(s) still named {remote_name}"));
        }
        *probe.remote_fid.lock().unwrap() = None;
        println!(
            "[probe] CLEANUP remote_leftover={leftover} local_exists_after={} total_errors={} rate_limit_hits={}",
            root.exists(),
            probe.error_count(),
            probe.rate_hits.load(Ordering::Relaxed)
        );
        for e in probe.errors.lock().unwrap().iter().take(20) {
            println!("[probe] ERROR-LOG {e}");
        }
    }
}

// ---------------------------------------------------------------------------
// Live folder-upload probe (ignored by default; it talks to a real account).
//
//   cargo test --lib live_upload_folder_probe -- --ignored --nocapture
//
// Uploads a 25-file / 3-level tree into `yunyu-probe-uf-<pid>`, checks the
// remote tree file by file, pauses once and resumes, then deletes everything.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod live_upload_folder_probe {
    use super::*;
    use crate::config::AppPaths;
    use crate::providers::{native_of, DriveProvider, ProviderId};

    fn payload(len: usize, seed: u64) -> Vec<u8> {
        (0..len)
            .map(|i| ((i as u64 * 31 + seed * 17) % 251) as u8)
            .collect()
    }

    async fn build_tree(root: &Path) -> AppResult<usize> {
        tokio::fs::create_dir_all(root.join("中层").join("深层")).await?;
        tokio::fs::create_dir_all(root.join("second")).await?;
        let mut count = 0;
        tokio::fs::write(root.join("empty.bin"), b"").await?;
        count += 1;
        tokio::fs::write(root.join("中文 名称.txt"), payload(2048, 1)).await?;
        count += 1;
        tokio::fs::write(root.join("second").join("big.bin"), payload(5 << 20, 7)).await?;
        count += 1;
        for index in 0..6u64 {
            tokio::fs::write(
                root.join("中层").join(format!("m{index}.bin")),
                payload(1024 + index as usize * 91, index + 3),
            )
            .await?;
            count += 1;
        }
        for index in 0..16u64 {
            tokio::fs::write(
                root.join("中层").join("深层").join(format!("d{index:02}.bin")),
                payload(512 + index as usize * 13, index + 11),
            )
            .await?;
            count += 1;
        }
        Ok(count)
    }

    async fn remote_tree(
        drive: &Arc<dyn DriveProvider>,
        fid: &str,
        prefix: &str,
        out: &mut Vec<(String, u64)>,
    ) -> AppResult<()> {
        let page = drive.list(fid).await?;
        for entry in page.entries {
            let path = format!("{prefix}/{}", entry.name);
            if entry.is_dir {
                let native = native_of(&entry.fid).to_string();
                Box::pin(remote_tree(drive, &native, &path, out)).await?;
            } else {
                out.push((path, entry.size));
            }
        }
        Ok(())
    }

    async fn local_tree(root: &Path, dir: &Path, prefix: &str, out: &mut Vec<(String, u64)>) {
        let Ok(mut reader) = tokio::fs::read_dir(dir).await else {
            return;
        };
        while let Ok(Some(entry)) = reader.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            let path = format!("{prefix}/{name}");
            let Ok(meta) = entry.metadata().await else {
                continue;
            };
            if meta.is_dir() {
                Box::pin(local_tree(root, &entry.path(), &path, out)).await;
            } else {
                out.push((path, meta.len()));
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "live: uploads a folder to the real cloud189 account; run with --ignored --nocapture"]
    async fn live_upload_folder_probe() {
        let app = tauri::Builder::<tauri::Wry>::default()
            .any_thread()
            .build(tauri::generate_context!())
            .expect("build headless tauri app");
        let handle: AppHandle = app.handle().clone();
        let paths = AppPaths::resolve().expect("app paths");
        // `PROBE_PROVIDER=quark cargo test ...` runs the same round trip against
        // another drive so a folder upload can be checked provider by provider.
        let _ = &paths;
        let which = std::env::var("PROBE_PROVIDER").unwrap_or_else(|_| "cloud189".to_string());
        let provider = ProviderId::parse(&which).expect("known provider id");
        let drive: Arc<dyn DriveProvider> =
            crate::share_live::drive(provider).expect("stored credentials");
        println!("[probe] provider={which}");

        let pid = std::process::id();
        let sandbox = std::env::temp_dir().join(format!("yunyu-probe-uf-local-{pid}"));
        let _ = std::fs::remove_dir_all(&sandbox);
        tokio::fs::create_dir_all(&sandbox).await.expect("mkdir");
        let tree = sandbox.join("tree");
        tokio::fs::create_dir_all(&tree).await.expect("mkdir tree");
        let expected = build_tree(&tree).await.expect("build tree");

        let remote_name = format!("yunyu-probe-uf-{pid}");
        let remote_root = native_of(&drive.make_dir("0", &remote_name).await.expect("mkdir remote"))
            .to_string();
        println!("[probe] remote={remote_name} local_files={expected}");

        let manager = TransferManager::new(4, 4, None);
        let dir = UploadDirRef {
            provider: which.clone(),
            pdir_fid: remote_root.clone(),
            path: tree.to_string_lossy().to_string(),
            name: remote_name.clone(),
            conflict: "rename".to_string(),
        };
        let task = manager
            .start_upload_folder(handle.clone(), Arc::clone(&drive), dir)
            .await
            .expect("start folder upload");
        let id = task.id.clone();

        let mut paused = false;
        let mut visible_max = 0usize;
        let started = Instant::now();
        let finished = loop {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let Some(now) = manager.snapshot(&id).await else {
                panic!("task vanished");
            };
            assert!(
                now.transferred <= now.size.max(1),
                "transferred {} > size {}",
                now.transferred,
                now.size
            );
            // A folder upload is *one* row: the per-file children must stay
            // hidden while they run, otherwise the list turns into a thousand
            // rows next to the folder (and the desktop into a thousand popups).
            let visible = manager.list().await;
            visible_max = visible_max.max(visible.len());
            assert!(
                visible.len() <= 1,
                "folder children leaked into the list: {} rows ({:?})",
                visible.len(),
                visible.iter().map(|t| t.name.clone()).collect::<Vec<_>>()
            );
            if !paused && now.transferred * 3 > now.size.max(1) && now.status == "running" {
                paused = true;
                manager.pause_many(std::slice::from_ref(&id)).await;
                println!(
                    "[probe] paused at {} / {} children={}/{}",
                    now.transferred, now.size, now.children_done, now.children_total
                );
                tokio::time::sleep(Duration::from_secs(3)).await;
                let after = manager.snapshot(&id).await.expect("task");
                println!(
                    "[probe] after 3s paused: transferred={} speed={:.0} status={}",
                    after.transferred, after.speed, after.status
                );
                assert_eq!(after.status, "paused", "pause did not take effect");
                assert_eq!(after.speed, 0.0, "a paused task must not report a speed");
                manager
                    .resume_upload_folder(handle.clone(), Arc::clone(&drive), &id)
                    .await
                    .expect("resume");
            }
            if matches!(now.status.as_str(), "done" | "failed") {
                break now;
            }
            assert!(
                started.elapsed() < Duration::from_secs(900),
                "folder upload timed out (status {})",
                now.status
            );
        };
        println!(
            "[probe] final status={} transferred={} size={} children={}/{} failed={} visible_max={} error={:?} in {:?}",
            finished.status,
            finished.transferred,
            finished.size,
            finished.children_done,
            finished.children_total,
            finished.children_failed,
            visible_max,
            finished.error,
            started.elapsed()
        );

        // Drives are eventually consistent after a commit: 123 云盘 listed the
        // tree one file short a few milliseconds after `upload_complete`. Give
        // the listing a couple of retries before calling it a missing file.
        let mut remote = Vec::new();
        for attempt in 0..4 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
            remote.clear();
            remote_tree(&drive, &remote_root, "", &mut remote)
                .await
                .expect("list remote");
            if remote.len() >= expected {
                break;
            }
            println!("[probe] listing retry {attempt}: {} files", remote.len());
        }
        let mut local = Vec::new();
        local_tree(&tree, &tree, "", &mut local).await;
        // 百度网盘 refuses 0-byte files, so they are expected to be missing.
        if which == "baidu" {
            local.retain(|(_, size)| *size > 0);
        }
        remote.sort();
        local.sort();
        let extras: Vec<_> = remote
            .iter()
            .filter(|(path, _)| !local.iter().any(|(lpath, _)| lpath == path))
            .cloned()
            .collect();
        let missing: Vec<_> = local
            .iter()
            .filter(|(path, _)| !remote.iter().any(|(rpath, _)| rpath == path))
            .cloned()
            .collect();
        let mismatched: Vec<_> = local
            .iter()
            .filter(|(path, size)| {
                !remote
                    .iter()
                    .any(|(rpath, rsize)| rpath == path && rsize == size)
            })
            .cloned()
            .collect();
        println!(
            "[probe] remote_files={} local_files={} extras={extras:?} missing={missing:?} mismatched={mismatched:?}",
            remote.len(),
            local.len()
        );

        // Clean up *before* asserting: a failed assertion used to leave the
        // probe folder behind and those leftovers piled up between runs.
        // Sweep every `yunyu-probe-uf*` root entry, not just this run's: an
        // earlier aborted run leaves its own folder behind and the leftover
        // check below counts them.
        if let Ok(root_page) = drive.list("0").await {
            for entry in root_page.entries {
                if entry.name.starts_with("yunyu-probe-uf") {
                    let _ = drive.delete(&[native_of(&entry.fid)]).await;
                }
            }
        }
        let _ = drive.delete(std::slice::from_ref(&remote_root)).await;
        // Never `recycle_clear()` here: it empties the *account's* bin, which is
        // somebody's real data. Delete settles lazily on 夸克, so poll instead.
        let mut leftover: Vec<String> = Vec::new();
        for attempt in 0..12 {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(800)).await;
            }
            let page = drive.list("0").await.expect("list root");
            leftover = page
                .entries
                .iter()
                .filter(|e| e.name.starts_with("yunyu-probe-uf"))
                .map(|e| e.name.clone())
                .collect();
            if leftover.is_empty() {
                break;
            }
        }
        let _ = std::fs::remove_dir_all(&sandbox);
        let page = drive.list("0").await.expect("list root");
        let _unused: Vec<_> = page
            .entries
            .iter()
            .filter(|e| e.name.starts_with("yunyu-probe-uf"))
            .map(|e| e.name.clone())
            .collect();
        println!("[probe] CLEANUP leftovers={leftover:?} local_exists={}", tree.exists());

        assert_eq!(finished.status, "done", "upload failed: {:?}", finished.error);
        assert_eq!(finished.children_done, expected as u64);
        assert_eq!(finished.children_failed, 0);
        assert_eq!(
            remote.len(),
            local.len(),
            "remote file count differs: extras={extras:?} missing={missing:?}"
        );
        assert!(mismatched.is_empty(), "missing/different: {mismatched:?}");
        assert!(leftover.is_empty(), "probe left entries behind: {leftover:?}");
        assert!(!tree.exists(), "local temp tree was not removed");
    }
}

#[cfg(test)]
mod probe_cleanup {
    use crate::config::AppPaths;
    use crate::providers::{native_of, Cloud189Provider, DriveProvider};
    use std::sync::Arc;

    /// Removes probe leftovers from the cloud189 root. Ignored by default.
    #[tokio::test]
    #[ignore = "live: deletes yunyu-probe* entries from the real account root"]
    async fn sweep_cloud189_probe_leftovers() {
        let paths = AppPaths::resolve().expect("app paths");
        let drive: Arc<dyn DriveProvider> =
            Arc::new(Cloud189Provider::load(&paths.config_dir).expect("cloud189 credentials"));
        let page = drive.list("0").await.expect("list root");
        let mut removed = 0;
        for entry in page.entries {
            if entry.name.starts_with("yunyu-") {
                let native = native_of(&entry.fid).to_string();
                match drive.delete(&[native]).await {
                    Ok(_) => {
                        removed += 1;
                        println!("[sweep] removed {}", entry.name);
                    }
                    Err(err) => println!("[sweep] failed {}: {err}", entry.name),
                }
            }
        }
        // Deliberately no `recycle_clear()`: it would empty the user's bin.
        let left = drive.list("0").await.expect("list root");
        let others: Vec<_> = left
            .entries
            .iter()
            .filter(|e| e.name.starts_with("yunyu-"))
            .map(|e| e.name.clone())
            .collect();
        println!("[sweep] removed={removed} remaining={others:?}");
        assert!(others.is_empty(), "leftovers: {others:?}");
    }
}

#[cfg(test)]
mod speed_hold_tests {
    use super::*;

    /// The readout must survive the stalls a segmented download always has,
    /// and still fall to "no speed" once the task really stopped.
    #[test]
    fn a_brief_stall_keeps_the_rate_and_a_long_one_drops_it() {
        let grace = Duration::from_millis(2500);
        let mut hold = SpeedHold::new();
        let start = Instant::now();
        let rate = 5.0 * 1024.0 * 1024.0;
        assert_eq!(hold.apply(rate, start, grace), rate);
        // One tick with no bytes: the row keeps showing 5 MB/s.
        assert_eq!(
            hold.apply(0.0, start + Duration::from_millis(400), grace),
            rate
        );
        assert_eq!(
            hold.apply(0.0, start + Duration::from_secs(2), grace),
            rate
        );
        // Past the grace window nothing is moving, so the dash is honest.
        assert_eq!(hold.apply(0.0, start + Duration::from_secs(3), grace), 0.0);
    }

    #[test]
    fn a_retry_forgets_the_old_rate() {
        let grace = Duration::from_millis(2500);
        let mut hold = SpeedHold::new();
        let start = Instant::now();
        let _ = hold.apply(3.0 * 1024.0 * 1024.0, start, grace);
        hold.reset();
        assert_eq!(
            hold.apply(0.0, start + Duration::from_millis(100), grace),
            0.0
        );
    }
}

#[cfg(test)]
mod drive_slots_tests {
    use super::*;

    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn blank(provider: &str) -> TransferTask {
        TransferTask {
            id: "t1".to_string(),
            kind: "download".to_string(),
            name: "a.bin".to_string(),
            fid: None,
            local_path: "/tmp/a.bin".to_string(),
            remote_dir_fid: None,
            size: 1,
            transferred: 0,
            speed: 0.0,
            status: "queued".to_string(),
            error: None,
            created_at: 1,
            updated_at: 1,
            rapid: false,
            prepared: 0,
            connections: 0,
            segments: 0,
            segments_done: 0,
            part_path: None,
            share: None,
            provider: provider.to_string(),
            cross: None,
            parent: None,
            hidden: false,
            listing: false,
            children_total: 0,
            children_done: 0,
            children_failed: 0,
            attempts: 0,
            retry_at: None,
            pinned: false,
            limit_kbps: None,
            folder: None,
            upload_dir: None,
        }
    }

    fn limits(entries: &[(&str, u64, u64, Option<u64>)]) -> HashMap<String, DriveLimit> {
        entries
            .iter()
            .map(|(id, downloads, uploads, cap)| {
                (
                    (*id).to_string(),
                    DriveLimit {
                        downloads: *downloads,
                        uploads: *uploads,
                        download_cap: *cap,
                        upload_cap: None,
                    },
                )
            })
            .collect()
    }

    #[tokio::test]
    // The guard is held across awaits on purpose: the limits are process-wide,
    // so the tests must not interleave.
    #[allow(clippy::await_holding_lock)]
    async fn one_drive_cannot_eat_another_drives_slots() {
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_drive_limits(limits(&[("slow", 1, 1, None)]));
        let manager = TransferManager::new(3, 3, None);

        // The first slot on "slow" is free; the second has to wait for it.
        let first = manager.acquire(&CancellationToken::new(), "slow").await;
        assert!(first.is_some());
        let blocked =
            tokio::time::timeout(Duration::from_millis(150), manager.acquire(&CancellationToken::new(), "slow"))
                .await;
        assert!(blocked.is_err(), "a second slot on a 1-slot drive must wait");

        // A different drive keeps its own budget while "slow" is saturated.
        let other = tokio::time::timeout(
            Duration::from_millis(150),
            manager.acquire(&CancellationToken::new(), "fast"),
        )
        .await;
        assert!(other.is_ok_and(|slot| slot.is_some()), "other drives are independent");

        drop(first);
        set_drive_limits(HashMap::new());
    }

    #[test]
    fn a_drive_cap_overrides_the_global_one_but_a_task_cap_wins() {
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_drive_limits(limits(&[("quark", 0, 0, Some(512))]));
        assert_eq!(drive_cap("quark", false), Some(512 * 1024));
        assert_eq!(drive_cap("quark", true), None, "uploads stay on the default");
        assert_eq!(drive_cap("aliyun", false), None, "unlisted drives keep the default");

        let mut task = blank("quark");
        assert_eq!(task_cap(&task, false), Some(512 * 1024));
        task.limit_kbps = Some(64);
        assert_eq!(task_cap(&task, false), Some(64 * 1024), "the task limit wins");

        set_drive_limits(HashMap::new());
    }
}
