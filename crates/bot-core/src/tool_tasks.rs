use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use async_stream::stream;
use bot_runtime_core::ToolContext;
use chrono::Utc;
use futures::{Stream, StreamExt};
use remi_agentloop::prelude::{
    AgentError, CancellationToken, ResumePayload, Tool, ToolOutput, ToolResult,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, Mutex};

use crate::CatEvent;

const STORE_DIR: &str = "tool_tasks";
const LEGACY_STORE_FILE: &str = "tool_tasks.json";
const MAX_COMPLETED_TASKS: usize = 100;
pub(crate) const PREVIEW_LINES: usize = 20;
const MAX_OUTPUT_LINES: usize = 500;
const EXTRA_OUTPUT_BYTES: usize = 1024 * 1024;

pub const TOOL_TASK_RUNNING: &str = "running";
pub const TOOL_TASK_COMPLETED: &str = "completed";
pub const TOOL_TASK_FAILED: &str = "failed";
pub const TOOL_TASK_CANCELLED: &str = "cancelled";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolTaskRecord {
    pub task_id: String,
    pub thread_id: String,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    pub tool_call_id: String,
    #[serde(default)]
    pub output_hidden: bool,
    pub tool_name: String,
    pub args: serde_json::Value,
    pub status: String,
    #[serde(default = "default_true")]
    pub background: bool,
    pub started_at: String,
    #[serde(default)]
    pub completed_at: Option<String>,
    #[serde(default)]
    pub elapsed_ms: Option<u64>,
    #[serde(default)]
    pub success: Option<bool>,
    #[serde(default)]
    pub result_preview: Option<String>,
    #[serde(default)]
    pub recent_output: Vec<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub notify_on_finish: bool,
    #[serde(default)]
    pub notification_delivered: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ToolTaskStore {
    tasks: HashMap<String, ToolTaskRecord>,
    // Only running tasks need extra lines. Keep them out of task snapshots,
    // the JSON store, completion notifications and ordinary list/get replies.
    #[serde(skip)]
    older_output: HashMap<String, OlderOutput>,
}

#[derive(Debug, Default)]
struct OlderOutput {
    lines: VecDeque<String>,
    bytes: usize,
}

impl OlderOutput {
    fn push(&mut self, line: String) {
        self.bytes += line.len();
        self.lines.push_back(line);
        while self.lines.len() > MAX_OUTPUT_LINES - PREVIEW_LINES || self.bytes > EXTRA_OUTPUT_BYTES
        {
            self.bytes -= self.lines.pop_front().unwrap().len();
        }
    }
}

#[derive(Debug)]
struct RunningTask {
    cancel: CancellationToken,
    abort: Option<tokio::task::AbortHandle>,
}

#[derive(Debug)]
struct PerThreadManager {
    thread_id: String,
    path: PathBuf,
    store: Mutex<ToolTaskStore>,
    persist_lock: Mutex<()>,
    running: Mutex<HashMap<String, RunningTask>>,
    completed_tx: broadcast::Sender<ToolTaskRecord>,
    side_event_tx: broadcast::Sender<(String, CatEvent)>,
}

impl PerThreadManager {
    async fn start_inner(
        &self,
        run_id: String,
        tool_call_id: String,
        tool_name: String,
        args: serde_json::Value,
        cancel: CancellationToken,
        app_id: Option<String>,
        output_hidden: bool,
    ) -> String {
        let task_id = uuid::Uuid::new_v4().to_string();
        let record = ToolTaskRecord {
            task_id: task_id.clone(),
            thread_id: self.thread_id.clone(),
            run_id,
            app_id,
            tool_call_id,
            output_hidden,
            tool_name,
            args,
            status: TOOL_TASK_RUNNING.to_string(),
            background: false,
            started_at: Utc::now().to_rfc3339(),
            completed_at: None,
            elapsed_ms: None,
            success: None,
            result_preview: None,
            recent_output: Vec::new(),
            message: None,
            notify_on_finish: false,
            notification_delivered: false,
        };
        self.running.lock().await.insert(
            task_id.clone(),
            RunningTask {
                cancel,
                abort: None,
            },
        );
        self.store
            .lock()
            .await
            .tasks
            .insert(task_id.clone(), record);
        let _ = self.save().await;
        task_id
    }

    async fn attach_abort_handle(&self, task_id: &str, abort: tokio::task::AbortHandle) {
        if let Some(running) = self.running.lock().await.get_mut(task_id) {
            running.abort = Some(abort);
        } else {
            abort.abort();
        }
    }

    async fn enable_completion_notification(&self, task_id: &str) -> Option<ToolTaskRecord> {
        let mut store = self.store.lock().await;
        let record = store.tasks.get_mut(task_id)?;
        record.notify_on_finish = true;
        let snapshot = record.clone();
        drop(store);
        if snapshot.status == TOOL_TASK_RUNNING {
            return None;
        }
        if !snapshot.notification_delivered {
            let _ = self.completed_tx.send(snapshot.clone());
        }
        Some(snapshot)
    }

    async fn claim_completion_notification(&self, task_id: &str) -> bool {
        let mut store = self.store.lock().await;
        let Some(record) = store.tasks.get_mut(task_id) else {
            return false;
        };
        if record.status == TOOL_TASK_RUNNING
            || !record.notify_on_finish
            || record.notification_delivered
        {
            return false;
        }
        record.notification_delivered = true;
        true
    }

    // Decide whether the owning stream can exit under the same lock that
    // publishes task completion. A terminal task must never fall between
    // checking for a pending delivery and checking for running work.
    async fn poll_completion(&self) -> (Option<ToolTaskRecord>, bool) {
        let mut store = self.store.lock().await;
        for record in store.tasks.values_mut() {
            if record.status != TOOL_TASK_RUNNING
                && record.notify_on_finish
                && !record.notification_delivered
            {
                record.notification_delivered = true;
                return (Some(record.clone()), false);
            }
        }
        (None, store.tasks.values().any(|t| t.status == TOOL_TASK_RUNNING))
    }

    async fn append_output(&self, task_id: &str, line: impl Into<String>) {
        let mut store = self.store.lock().await;
        let Some(record) = store
            .tasks
            .get_mut(task_id)
            .filter(|t| t.status == TOOL_TASK_RUNNING)
        else {
            return;
        };
        record.recent_output.push(line.into());
        if record.recent_output.len() > PREVIEW_LINES {
            let older = record.recent_output.remove(0);
            store
                .older_output
                .entry(task_id.to_owned())
                .or_default()
                .push(older);
        }
    }

    async fn replace_output(&self, task_id: &str, mut output: Vec<String>) {
        let mut store = self.store.lock().await;
        let Some(record) = store
            .tasks
            .get_mut(task_id)
            .filter(|t| t.status == TOOL_TASK_RUNNING)
        else {
            return;
        };
        record.recent_output = output.split_off(output.len().saturating_sub(PREVIEW_LINES));
        // PTY updates replace the screen, so earlier snapshots must disappear.
        store.older_output.remove(task_id);
        if !output.is_empty() {
            let mut older = OlderOutput::default();
            for line in output {
                older.push(line);
            }
            store.older_output.insert(task_id.to_owned(), older);
        }
    }

    async fn finish(
        &self,
        task_id: &str,
        success: bool,
        elapsed_ms: u64,
        result_preview: String,
    ) -> Option<ToolTaskRecord> {
        self.running.lock().await.remove(task_id);
        let mut store = self.store.lock().await;
        store.older_output.remove(task_id);
        let record = store.tasks.get_mut(task_id)?;
        if record.status != TOOL_TASK_RUNNING {
            return Some(record.clone());
        }
        record.status = if success {
            TOOL_TASK_COMPLETED
        } else {
            TOOL_TASK_FAILED
        }
        .to_string();
        record.completed_at = Some(Utc::now().to_rfc3339());
        record.elapsed_ms = Some(elapsed_ms);
        record.success = Some(success);
        record.result_preview = Some(result_preview);
        let cloned = record.clone();
        drop(store);
        let _ = self.save().await;
        // Also release a parked waiter for tasks without model notifications.
        // The receiver claims notify_on_finish exactly once before injecting.
        let _ = self.completed_tx.send(cloned.clone());
        Some(cloned)
    }

    async fn cancel(&self, task_id: &str) -> Option<ToolTaskRecord> {
        if let Some(running) = self.running.lock().await.remove(task_id) {
            running.cancel.cancel();
            if let Some(abort) = running.abort {
                abort.abort();
            }
        }
        let mut store = self.store.lock().await;
        store.older_output.remove(task_id);
        let record = store.tasks.get_mut(task_id)?;
        let mut changed = false;
        if record.status == TOOL_TASK_RUNNING {
            let started_at = chrono::DateTime::parse_from_rfc3339(&record.started_at).ok();
            record.status = TOOL_TASK_CANCELLED.to_string();
            let completed_at = Utc::now();
            record.completed_at = Some(completed_at.to_rfc3339());
            record.elapsed_ms = started_at.map(|started_at| {
                completed_at
                    .signed_duration_since(started_at.with_timezone(&Utc))
                    .num_milliseconds()
                    .max(0) as u64
            });
            record.success = Some(false);
            record.message = Some("cancelled".to_string());
            changed = true;
        }
        let cloned = record.clone();
        drop(store);
        if changed {
            let _ = self.save().await;
            let _ = self.completed_tx.send(cloned.clone());
        }
        Some(cloned)
    }

    async fn cancel_all_running(&self) -> Vec<ToolTaskRecord> {
        let ids: Vec<String> = {
            let store = self.store.lock().await;
            store
                .tasks
                .values()
                .filter(|t| t.status == TOOL_TASK_RUNNING)
                .map(|t| t.task_id.clone())
                .collect()
        };
        let mut cancelled = Vec::new();
        for id in ids {
            if let Some(task) = self.cancel(&id).await {
                cancelled.push(task);
            }
        }
        cancelled
    }

    async fn list(&self) -> Vec<ToolTaskRecord> {
        let mut records: Vec<ToolTaskRecord> = self
            .store
            .lock()
            .await
            .tasks
            .values()
            .filter(|task| task.background)
            .cloned()
            .collect();
        records.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        records
    }

    async fn list_timeline(&self) -> Vec<ToolTaskRecord> {
        let mut records: Vec<ToolTaskRecord> =
            self.store.lock().await.tasks.values().cloned().collect();
        records.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        records
    }

    async fn get(&self, task_id: &str, limit: Option<usize>) -> Option<ToolTaskRecord> {
        let store = self.store.lock().await;
        let mut task = store.tasks.get(task_id)?.clone();
        if let Some(limit) = limit {
            // An explicit tail request must not also return the whole result.
            // Use the normalized result after completion, including on reload.
            task.recent_output =
                if let Some(result) = task.result_preview.take().filter(|s| !s.is_empty()) {
                    output_tail(&result, limit)
                } else {
                    let older = store
                        .older_output
                        .get(task_id)
                        .into_iter()
                        .flat_map(|o| &o.lines);
                    let mut lines: Vec<_> = older
                        .chain(&task.recent_output)
                        .rev()
                        .take(limit)
                        .cloned()
                        .collect();
                    lines.reverse();
                    lines
                };
        }
        Some(task)
    }

    async fn promote_to_background(&self, task_id: &str, notify: bool) -> Option<ToolTaskRecord> {
        let mut store = self.store.lock().await;
        let record = store.tasks.get_mut(task_id)?;
        record.background = true;
        if notify {
            record.notify_on_finish = true;
        }
        let snapshot = record.clone();
        drop(store);
        let _ = self.save().await;
        if snapshot.status != TOOL_TASK_RUNNING
            && snapshot.notify_on_finish
            && !snapshot.notification_delivered
        {
            let _ = self.completed_tx.send(snapshot.clone());
        }
        Some(snapshot)
    }

    async fn remove_foreground(&self, task_id: &str) {
        self.running.lock().await.remove(task_id);
    }

    async fn is_thread_running(&self) -> bool {
        self.store
            .lock()
            .await
            .tasks
            .values()
            .any(|t| t.status == TOOL_TASK_RUNNING)
    }

    async fn save(&self) -> Result<()> {
        let _guard = self.persist_lock.lock().await;
        let mut store = self.store.lock().await;
        prune_completed_tasks(&mut store);
        let raw = serde_json::to_string_pretty(&*store)?;
        let path = self.path.clone();
        drop(store);
        tokio::task::spawn_blocking(move || save_store_raw(&path, raw))
            .await
            .map_err(|err| anyhow::anyhow!("tool task store writer failed: {err}"))?
    }
}

#[derive(Debug)]
pub struct ToolTaskManager {
    store_dir: PathBuf,
    threads: Mutex<HashMap<String, Arc<PerThreadManager>>>,
    /// Maps task_id -> thread_id for cross-thread lookups (cancel, get, etc.)
    task_thread_map: Mutex<HashMap<String, String>>,
}

impl ToolTaskManager {
    pub fn load(data_dir: impl AsRef<Path>) -> Result<Arc<Self>> {
        let data_dir = data_dir.as_ref().to_path_buf();
        let store_dir = data_dir.join(STORE_DIR);
        Self::load_from_paths(store_dir, Some(data_dir.join(LEGACY_STORE_FILE)))
    }

    pub fn load_store_dir(store_dir: impl AsRef<Path>) -> Result<Arc<Self>> {
        Self::load_from_paths(store_dir.as_ref().to_path_buf(), None)
    }

    fn load_from_paths(store_dir: PathBuf, legacy: Option<PathBuf>) -> Result<Arc<Self>> {
        std::fs::create_dir_all(&store_dir).with_context(|| "creating tool task dir")?;
        let mut source_paths = Vec::new();
        if let Some(legacy) = legacy.filter(|path| path.exists()) {
            source_paths.push(legacy);
        }
        for entry in std::fs::read_dir(&store_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) == Some("json") {
                source_paths.push(path);
            }
        }

        let mut grouped: HashMap<String, ToolTaskStore> = HashMap::new();
        for path in &source_paths {
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            let store = serde_json::from_str::<ToolTaskStore>(&raw)
                .with_context(|| format!("parsing {}", path.display()))?;
            let fallback_thread_id = path
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or_default()
                .to_string();
            for (task_id, mut task) in store.tasks {
                if task.thread_id.is_empty() {
                    task.thread_id = fallback_thread_id.clone();
                }
                grouped
                    .entry(task.thread_id.clone())
                    .or_default()
                    .tasks
                    .insert(task_id, task);
            }
        }

        let mut threads = HashMap::new();
        let mut task_thread_map = HashMap::new();
        let mut destination_paths = std::collections::HashSet::new();
        for (thread_id, mut store) in grouped {
            normalize_loaded_store(&mut store);
            let path = thread_store_path(&store_dir, &thread_id);
            save_store(&path, &store)?;
            destination_paths.insert(path.clone());
            for task_id in store.tasks.keys() {
                task_thread_map.insert(task_id.clone(), thread_id.clone());
            }
            threads.insert(
                thread_id.clone(),
                Arc::new(PerThreadManager {
                    thread_id,
                    path,
                    store: Mutex::new(store),
                    persist_lock: Mutex::new(()),
                    running: Mutex::new(HashMap::new()),
                    completed_tx: broadcast::channel(64).0,
                    side_event_tx: broadcast::channel(256).0,
                }),
            );
        }
        for path in source_paths {
            if !destination_paths.contains(&path) {
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(Arc::new(Self {
            store_dir,
            threads: Mutex::new(threads),
            task_thread_map: Mutex::new(task_thread_map),
        }))
    }

    fn load_per_thread(store_dir: &Path, thread_id: &str) -> Result<Arc<PerThreadManager>> {
        let path = thread_store_path(store_dir, thread_id);
        let mut store = match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str::<ToolTaskStore>(&raw)
                .with_context(|| format!("parsing {}", path.display()))?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => ToolTaskStore::default(),
            Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
        };
        normalize_loaded_store(&mut store);
        save_store(&path, &store)?;
        Ok(Arc::new(PerThreadManager {
            thread_id: thread_id.to_string(),
            path,
            store: Mutex::new(store),
            persist_lock: Mutex::new(()),
            running: Mutex::new(HashMap::new()),
            completed_tx: broadcast::channel(64).0,
            side_event_tx: broadcast::channel(256).0,
        }))
    }

    async fn get_thread(&self, thread_id: &str) -> Result<Arc<PerThreadManager>> {
        {
            let threads = self.threads.lock().await;
            if let Some(mgr) = threads.get(thread_id) {
                return Ok(Arc::clone(mgr));
            }
        }
        let mgr = Self::load_per_thread(&self.store_dir, thread_id)?;
        let mut threads = self.threads.lock().await;
        // Double-check after acquiring lock
        if let Some(existing) = threads.get(thread_id) {
            return Ok(Arc::clone(existing));
        }
        threads.insert(thread_id.to_string(), Arc::clone(&mgr));
        Ok(mgr)
    }

    pub async fn start(
        &self,
        thread_id: String,
        run_id: String,
        tool_call_id: String,
        tool_name: String,
        args: serde_json::Value,
        cancel: CancellationToken,
    ) -> Result<String> {
        let mgr = self.get_thread(&thread_id).await?;
        let task_id = mgr
            .start_inner(run_id, tool_call_id, tool_name, args, cancel, None, false)
            .await;
        self.task_thread_map
            .lock()
            .await
            .insert(task_id.clone(), thread_id);
        Ok(task_id)
    }

    pub async fn start_with_app_id(
        &self,
        thread_id: String,
        run_id: String,
        tool_call_id: String,
        tool_name: String,
        args: serde_json::Value,
        cancel: CancellationToken,
        app_id: Option<String>,
    ) -> Result<String> {
        self.start_with_visibility(thread_id, run_id, tool_call_id, tool_name, args, cancel, app_id, false).await
    }

    pub(crate) async fn start_with_visibility(
        &self,
        thread_id: String,
        run_id: String,
        tool_call_id: String,
        tool_name: String,
        args: serde_json::Value,
        cancel: CancellationToken,
        app_id: Option<String>,
        output_hidden: bool,
    ) -> Result<String> {
        let mgr = self.get_thread(&thread_id).await?;
        let task_id = mgr
            .start_inner(run_id, tool_call_id, tool_name, args, cancel, app_id, output_hidden)
            .await;
        self.task_thread_map
            .lock()
            .await
            .insert(task_id.clone(), thread_id);
        Ok(task_id)
    }

    pub async fn attach_abort_handle(&self, task_id: &str, abort: tokio::task::AbortHandle) {
        if let Some(thread_id) = self.task_thread_map.lock().await.get(task_id).cloned() {
            if let Ok(mgr) = self.get_thread(&thread_id).await {
                mgr.attach_abort_handle(task_id, abort).await;
            }
        }
    }

    pub async fn enable_completion_notification(&self, task_id: &str) -> Option<ToolTaskRecord> {
        let thread_id = self.task_thread_map.lock().await.get(task_id)?.clone();
        let mgr = self.get_thread(&thread_id).await.ok()?;
        mgr.enable_completion_notification(task_id).await
    }

    pub async fn promote_to_background(
        &self,
        task_id: &str,
        notify: bool,
    ) -> Option<ToolTaskRecord> {
        let thread_id = self.task_thread_map.lock().await.get(task_id)?.clone();
        let mgr = self.get_thread(&thread_id).await.ok()?;
        mgr.promote_to_background(task_id, notify).await
    }

    pub async fn remove_foreground(&self, task_id: &str) {
        let thread_id = self.task_thread_map.lock().await.get(task_id).cloned();
        if let Some(thread_id) = thread_id {
            if let Ok(mgr) = self.get_thread(&thread_id).await {
                mgr.remove_foreground(task_id).await;
            }
        }
    }

    pub async fn claim_completion_notification(&self, task_id: &str) -> bool {
        let thread_id = match self.task_thread_map.lock().await.get(task_id).cloned() {
            Some(t) => t,
            None => return false,
        };
        let mgr = match self.get_thread(&thread_id).await {
            Ok(m) => m,
            Err(_) => return false,
        };
        mgr.claim_completion_notification(task_id).await
    }

    pub async fn claim_pending_completion_notification(
        &self,
        thread_id: &str,
    ) -> Option<ToolTaskRecord> {
        self.poll_completion(thread_id).await.0
    }

    pub(crate) async fn poll_completion(&self, thread_id: &str) -> (Option<ToolTaskRecord>, bool) {
        match self.get_thread(thread_id).await {
            Ok(manager) => manager.poll_completion().await,
            Err(_) => (None, false),
        }
    }

    pub async fn append_output(&self, task_id: &str, line: impl Into<String>) {
        if let Some(thread_id) = self.task_thread_map.lock().await.get(task_id).cloned() {
            if let Ok(mgr) = self.get_thread(&thread_id).await {
                mgr.append_output(task_id, line).await;
            }
        }
    }

    pub async fn replace_output(&self, task_id: &str, output: Vec<String>) {
        if let Some(thread_id) = self.task_thread_map.lock().await.get(task_id).cloned() {
            if let Ok(mgr) = self.get_thread(&thread_id).await {
                mgr.replace_output(task_id, output).await;
            }
        }
    }

    pub async fn finish(
        &self,
        task_id: &str,
        success: bool,
        elapsed_ms: u64,
        result_preview: String,
    ) -> Option<ToolTaskRecord> {
        let thread_id = self.task_thread_map.lock().await.get(task_id)?.clone();
        let mgr = self.get_thread(&thread_id).await.ok()?;
        mgr.finish(task_id, success, elapsed_ms, result_preview)
            .await
    }

    pub async fn subscribe_completed(
        &self,
        thread_id: &str,
    ) -> broadcast::Receiver<ToolTaskRecord> {
        let mgr = self.get_thread(thread_id).await.unwrap();
        mgr.completed_tx.subscribe()
    }

    pub async fn subscribe_side_events(
        &self,
        thread_id: &str,
    ) -> broadcast::Receiver<(String, CatEvent)> {
        let mgr = self.get_thread(thread_id).await.unwrap();
        mgr.side_event_tx.subscribe()
    }

    pub async fn publish_side_event(&self, thread_id: String, event: CatEvent) {
        if let Ok(mgr) = self.get_thread(&thread_id).await {
            let _ = mgr.side_event_tx.send((thread_id, event));
        }
    }

    pub async fn cancel(&self, task_id: &str) -> Option<ToolTaskRecord> {
        let thread_id = self.task_thread_map.lock().await.get(task_id)?.clone();
        let mgr = self.get_thread(&thread_id).await.ok()?;
        mgr.cancel(task_id).await
    }

    pub async fn cancel_thread(&self, thread_id: &str) -> Vec<ToolTaskRecord> {
        let mgr = match self.get_thread(thread_id).await {
            Ok(m) => m,
            Err(_) => return Vec::new(),
        };
        mgr.cancel_all_running().await
    }

    pub async fn list(&self, thread_id: Option<&str>) -> Vec<ToolTaskRecord> {
        if let Some(tid) = thread_id {
            match self.get_thread(tid).await {
                Ok(mgr) => mgr.list().await,
                Err(_) => Vec::new(),
            }
        } else {
            // List all threads
            let threads = self.threads.lock().await;
            let mut all = Vec::new();
            for mgr in threads.values() {
                all.extend(mgr.list().await);
            }
            all.sort_by(|a, b| b.started_at.cmp(&a.started_at));
            all
        }
    }

    pub async fn list_session_timeline(&self, thread_id: &str) -> Vec<ToolTaskRecord> {
        match self.get_thread(thread_id).await {
            Ok(mgr) => mgr.list_timeline().await,
            Err(_) => Vec::new(),
        }
    }

    pub async fn list_session_background(&self, thread_id: &str) -> Vec<ToolTaskRecord> {
        let records = self.list(Some(thread_id)).await;
        let mut running = records
            .iter()
            .filter(|task| task.background && task.status == TOOL_TASK_RUNNING)
            .cloned()
            .collect::<Vec<_>>();
        running.sort_by(|a, b| a.started_at.cmp(&b.started_at));
        let mut completed = records
            .into_iter()
            .filter(|task| task.background && task.status != TOOL_TASK_RUNNING)
            .collect::<Vec<_>>();
        completed.sort_by(|a, b| b.completed_at.cmp(&a.completed_at));
        completed.truncate(5);
        running.extend(completed);
        running
    }

    pub async fn get(&self, task_id: &str) -> Option<ToolTaskRecord> {
        self.get_with_limit(task_id, None).await
    }

    async fn get_with_limit(&self, task_id: &str, limit: Option<usize>) -> Option<ToolTaskRecord> {
        let thread_id = self.task_thread_map.lock().await.get(task_id)?.clone();
        let mgr = self.get_thread(&thread_id).await.ok()?;
        mgr.get(task_id, limit).await
    }

    pub async fn is_thread_running(&self, thread_id: &str) -> bool {
        match self.get_thread(thread_id).await {
            Ok(mgr) => mgr.is_thread_running().await,
            Err(_) => false,
        }
    }
}

fn thread_store_path(store_dir: &Path, thread_id: &str) -> PathBuf {
    let digest = Sha256::digest(thread_id.as_bytes());
    let name = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    store_dir.join(format!("{name}.json"))
}

fn normalize_loaded_store(store: &mut ToolTaskStore) {
    let now = Utc::now().to_rfc3339();
    for task in store.tasks.values_mut() {
        if task.status == TOOL_TASK_RUNNING {
            task.status = TOOL_TASK_CANCELLED.to_string();
            task.completed_at = Some(now.clone());
            task.success = Some(false);
            task.message = Some("cancelled because remi-cat restarted".to_string());
        }
        task.notification_delivered = true;
    }
    prune_completed_tasks(store);
}

fn prune_completed_tasks(store: &mut ToolTaskStore) {
    let mut completed = store
        .tasks
        .values()
        .filter(|task| task.status != TOOL_TASK_RUNNING)
        .map(|task| {
            (
                task.completed_at.as_deref().unwrap_or_default().to_string(),
                task.task_id.clone(),
            )
        })
        .collect::<Vec<_>>();
    if completed.len() <= MAX_COMPLETED_TASKS {
        return;
    }
    completed.sort_unstable();
    let remove_count = completed.len() - MAX_COMPLETED_TASKS;
    for (_, task_id) in completed.into_iter().take(remove_count) {
        store.tasks.remove(&task_id);
    }
}

fn save_store(path: &Path, store: &ToolTaskStore) -> Result<()> {
    save_store_raw(path, serde_json::to_string_pretty(store)?)
}

fn save_store_raw(path: &Path, raw: String) -> Result<()> {
    let parent = path
        .parent()
        .context("tool task store path has no parent")?;
    std::fs::create_dir_all(parent)?;
    let temp_path = parent.join(format!(".tool-tasks-{}.tmp", uuid::Uuid::new_v4()));
    std::fs::write(&temp_path, raw)?;
    std::fs::rename(&temp_path, path)?;
    Ok(())
}

pub(crate) fn output_tail(text: &str, limit: usize) -> Vec<String> {
    let mut lines: Vec<_> = text.lines().rev().take(limit).map(str::to_owned).collect();
    lines.reverse();
    lines
}

#[derive(Clone)]
pub struct ToolTasksTool {
    manager: Arc<ToolTaskManager>,
}

impl ToolTasksTool {
    pub fn new(manager: Arc<ToolTaskManager>) -> Self {
        Self { manager }
    }
}

impl Tool for ToolTasksTool {
    fn name(&self) -> &str {
        "tool_tasks"
    }

    fn description(&self) -> &str {
        "List, inspect, or cancel background tool tasks. For get and cancel, success describes the operation and task_success describes the task. Wait for completion notifications instead of polling."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["list", "get", "cancel"] },
                "task_id": { "type": "string", "description": "Required for get and cancel." },
                "limit": {
                    "type": "integer", "minimum": 1, "maximum": MAX_OUTPUT_LINES,
                    "description": "For get only. Return up to this many most recent lines in recent_output, without the full result_preview. Omit for the usual 20-line preview and final result."
                }
            },
            "required": ["action"]
        })
    }

    fn execute(
        &self,
        arguments: serde_json::Value,
        _resume: Option<ResumePayload>,
        ctx: ToolContext,
    ) -> impl std::future::Future<
        Output = Result<ToolResult<impl Stream<Item = ToolOutput> + 'static>, AgentError>,
    > {
        let manager = Arc::clone(&self.manager);
        async move {
            let action = arguments["action"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let metadata = ctx.metadata();
            let fallback_thread_id = ctx.thread_id().0;
            let thread_id = metadata
                .as_ref()
                .and_then(|value| value.get("thread_id"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(&fallback_thread_id)
                .to_string();
            Ok(ToolResult::Output(
                stream! {
                    use crate::runtime::collaboration::failure;
                    let limit = arguments.get("limit").filter(|v| !v.is_null());
                    let lines = limit.and_then(|v| v.as_u64()).and_then(|n| usize::try_from(n).ok())
                        .filter(|n| (1..=MAX_OUTPUT_LINES).contains(n));
                    let value = match action.as_str() {
                        _ if limit.is_some() && (action != "get" || lines.is_none()) =>
                            failure(format!("limit requires action=get and an integer from 1 to {MAX_OUTPUT_LINES}.")),
                        "list" => serde_json::to_value(manager.list_session_background(&thread_id).await)
                            .unwrap_or_else(|_| serde_json::json!([])),
                        "get" | "cancel" => {
                            let id = arguments["task_id"].as_str().unwrap_or_default().trim();
                            let task = manager.get_with_limit(id, lines).await.filter(|t| t.thread_id == thread_id && t.background);
                            let task = if action == "cancel" && task.is_some() {
                                manager.cancel(id).await
                            } else {
                                task
                            };
                            match task {
                                None if id.is_empty() => failure("Include task_id for get or cancel. Copy it from tool_tasks with action=list."),
                                None => failure("No background task matches that ID in this conversation. Use tool_tasks with action=list and copy task_id, not a session ID."),
                                Some(task) if action == "cancel" && task.status != TOOL_TASK_CANCELLED =>
                                    failure(format!("The task already ended ({}). Use get to view the result. No cancellation is needed.", task.status)),
                                Some(task) => {
                                    // The operation succeeded even if the task failed or was cancelled.
                                    let mut value = serde_json::json!(task);
                                    value["task_success"] = value["success"].take();
                                    value["success"] = serde_json::json!(true);
                                    value
                                }
                            }
                        }
                        _ => failure("Choose action=list, get or cancel. Include task_id for get and cancel."),
                    };
                    yield ToolOutput::text(serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()));
                }
                .boxed(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_context(thread_id: &str) -> ToolContext {
        ToolContext::with_ids(
            serde_json::from_value(serde_json::json!(thread_id))
                .expect("thread_id should deserialize"),
            serde_json::from_value(serde_json::json!("test-run"))
                .expect("run_id should deserialize"),
            bot_runtime_core::ChatCtxState::default(),
        )
    }

    fn tool_context_with_outer_thread(inner_thread_id: &str, outer_thread_id: &str) -> ToolContext {
        ToolContext::with_ids(
            serde_json::from_value(serde_json::json!(inner_thread_id))
                .expect("thread_id should deserialize"),
            serde_json::from_value(serde_json::json!("test-run"))
                .expect("run_id should deserialize"),
            bot_runtime_core::ChatCtxState {
                metadata: Some(serde_json::json!({"thread_id": outer_thread_id})),
                ..bot_runtime_core::ChatCtxState::default()
            },
        )
    }

    async fn get_with_tool(tool: &ToolTasksTool, thread_id: &str, task_id: &str) -> ToolTaskRecord {
        serde_json::from_value(task_operation(tool, thread_id, task_id, "get").await).unwrap()
    }

    async fn task_operation(
        tool: &ToolTasksTool,
        thread_id: &str,
        task_id: &str,
        action: &str,
    ) -> serde_json::Value {
        call_tool(
            tool,
            thread_id,
            serde_json::json!({"action": action, "task_id": task_id}),
        )
        .await
    }

    async fn call_tool(
        tool: &ToolTasksTool,
        thread_id: &str,
        args: serde_json::Value,
    ) -> serde_json::Value {
        let result = tool
            .execute(args, None, tool_context(thread_id))
            .await
            .expect("tool_tasks get should succeed");
        let ToolResult::Output(mut stream) = result else {
            panic!("expected tool output");
        };
        let output = match stream.next().await {
            Some(ToolOutput::Result(content)) => content.text_content(),
            other => panic!("expected text output, got {other:?}"),
        };
        serde_json::from_str(&output).expect("tool output should contain a task record")
    }

    fn temp_data_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "remi-cat-tool-tasks-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn last_task_wakes_owner_and_is_claimed_only_once() {
        let manager = ToolTaskManager::load(temp_data_dir("last-task")).unwrap();
        let mut rx = manager.subscribe_completed("s").await;
        for cancel in [false, true] {
            let id = manager.start("s".into(), "r".into(), "c".into(), "bash".into(),
                serde_json::json!({}), CancellationToken::new()).await.unwrap();
            manager.enable_completion_notification(&id).await;
            assert!(manager.poll_completion("s").await.1);
            if cancel {
                manager.cancel(&id).await.unwrap();
            } else {
                manager.finish(&id, true, 1, "done".into()).await.unwrap();
            }
            assert_eq!(rx.try_recv().unwrap().task_id, id);
            assert_eq!(manager.poll_completion("s").await.0.unwrap().task_id, id);
            assert!(!manager.claim_completion_notification(&id).await);
            assert!(matches!(manager.poll_completion("s").await, (None, false)));
        }
    }

    fn stored_task(task_id: &str, thread_id: &str) -> ToolTaskRecord {
        ToolTaskRecord {
            output_hidden: false,
            task_id: task_id.to_string(),
            thread_id: thread_id.to_string(),
            run_id: "run-a".to_string(),
            app_id: None,
            tool_call_id: format!("call-{task_id}"),
            tool_name: "bash".to_string(),
            args: serde_json::json!({}),
            status: TOOL_TASK_COMPLETED.to_string(),
            background: true,
            started_at: "2026-07-09T00:00:00Z".to_string(),
            completed_at: Some("2026-07-09T00:00:01Z".to_string()),
            elapsed_ms: Some(1_000),
            success: Some(true),
            result_preview: Some("done".to_string()),
            recent_output: Vec::new(),
            message: None,
            notify_on_finish: false,
            notification_delivered: true,
        }
    }

    #[tokio::test]
    async fn manager_tracks_filters_finishes_and_cancels_tasks() {
        let dir = temp_data_dir("state");
        let manager = ToolTaskManager::load(&dir).unwrap();

        let first = manager
            .start(
                "thread-a".to_string(),
                "run-a".to_string(),
                "call-a".to_string(),
                "bash".to_string(),
                serde_json::json!({"command": "sleep 60"}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let second_cancel = CancellationToken::new();
        let second = manager
            .start(
                "thread-b".to_string(),
                "run-b".to_string(),
                "call-b".to_string(),
                "ssh".to_string(),
                serde_json::json!({"command": "sleep 60"}),
                second_cancel.clone(),
            )
            .await
            .unwrap();
        manager.promote_to_background(&first, false).await.unwrap();
        manager.promote_to_background(&second, false).await.unwrap();

        assert_eq!(manager.list(Some("thread-a")).await.len(), 1);
        assert!(manager.is_thread_running("thread-a").await);
        assert!(manager.is_thread_running("thread-b").await);

        for index in 0..25 {
            manager.append_output(&first, format!("line-{index}")).await;
        }
        let first_record = manager.get(&first).await.unwrap();
        assert_eq!(first_record.recent_output.len(), 20);
        assert_eq!(first_record.recent_output.first().unwrap(), "line-5");
        assert_eq!(first_record.recent_output.last().unwrap(), "line-24");

        let finished = manager
            .finish(&first, true, 123, "done".to_string())
            .await
            .unwrap();
        assert_eq!(finished.status, TOOL_TASK_COMPLETED);
        assert_eq!(finished.elapsed_ms, Some(123));
        assert_eq!(finished.result_preview.as_deref(), Some("done"));
        assert!(!manager.is_thread_running("thread-a").await);

        let cancelled = manager.cancel_thread("thread-b").await;
        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0].task_id, second);
        assert_eq!(cancelled[0].status, TOOL_TASK_CANCELLED);
        assert!(second_cancel.is_cancelled());
        assert!(!manager.is_thread_running("thread-b").await);
    }

    #[tokio::test]
    async fn get_limit_reads_a_tail_without_expanding_other_task_responses() {
        use serde_json::json;
        let dir = temp_data_dir("limit");
        let manager = ToolTaskManager::load(&dir).unwrap();
        let tool = ToolTasksTool::new(manager.clone());
        let id = manager
            .start(
                "s".into(),
                "run".into(),
                "call".into(),
                "bash".into(),
                json!({}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let get = |limit| json!({"action":"get", "task_id":id, "limit":limit});
        let lines: Vec<_> = (1..=550).map(|n| format!("line-{n}")).collect();
        for line in &lines {
            manager.append_output(&id, line.clone()).await;
        }
        assert_eq!(call_tool(&tool, "s", get(50)).await["success"], false);
        manager.promote_to_background(&id, true).await.unwrap();
        assert_eq!(call_tool(&tool, "other", get(50)).await["success"], false);
        for n in [1, 20, 50, 500] {
            let reply = call_tool(&tool, "s", get(n)).await;
            assert_eq!(reply["recent_output"], json!(&lines[550 - n..]));
        }
        assert_eq!(
            get_with_tool(&tool, "s", &id).await.recent_output,
            lines[530..]
        );
        assert_eq!(
            manager.list_session_timeline("s").await[0].recent_output,
            lines[530..]
        );
        let saved = std::fs::read_to_string(thread_store_path(&dir.join(STORE_DIR), "s")).unwrap();
        assert!(!saved.contains("line-500"));
        for bad in [json!(0), json!(-1), json!(501), json!(1.5), json!("20")] {
            let args = json!({"action":"get","task_id":id,"limit":bad});
            assert_eq!(call_tool(&tool, "s", args).await["success"], false);
        }
        let cancel = json!({"action":"cancel","task_id":id,"limit":1});
        assert_eq!(call_tool(&tool, "s", cancel).await["success"], false);
        assert!(manager.is_thread_running("s").await);
        manager.replace_output(&id, lines[..40].to_vec()).await;
        assert_eq!(
            call_tool(&tool, "s", get(50)).await["recent_output"],
            json!(&lines[..40])
        );
        manager
            .finish(&id, false, 100, lines.join("\n"))
            .await
            .unwrap();
        let reloaded = ToolTasksTool::new(ToolTaskManager::load(&dir).unwrap());
        for reader in [&tool, &reloaded] {
            let result = call_tool(reader, "s", get(50)).await;
            assert_eq!(result["recent_output"], json!(&lines[500..]));
            assert_eq!(result["task_success"], false);
            assert_eq!(result["success"], true);
            assert!(result["result_preview"].is_null());
            assert_eq!(
                get_with_tool(reader, "s", &id)
                    .await
                    .result_preview
                    .unwrap(),
                lines.join("\n")
            );
        }
    }

    #[tokio::test]
    async fn tool_get_returns_background_task_while_running_and_after_completion() {
        let manager = Arc::new(ToolTaskManager::load(temp_data_dir("tool-get")).unwrap());
        let tool = ToolTasksTool::new(Arc::clone(&manager));
        let task_id = manager
            .start(
                "thread-a".to_string(),
                "run-a".to_string(),
                "call-a".to_string(),
                "bash".to_string(),
                serde_json::json!({"command": "echo start; sleep 25; echo end"}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        manager.promote_to_background(&task_id, true).await.unwrap();
        manager.append_output(&task_id, "start").await;

        let missing = task_operation(&tool, "other", &task_id, "cancel").await;
        assert_eq!(missing["success"], false);
        assert!(missing["message"].as_str().unwrap().contains("task_id"));
        let running = get_with_tool(&tool, "thread-a", &task_id).await;
        assert_eq!(running.status, TOOL_TASK_RUNNING);
        assert_eq!(running.recent_output, vec!["start"]);

        manager.append_output(&task_id, "end").await;
        manager
            .finish(&task_id, true, 25_000, "start\nend".to_string())
            .await
            .unwrap();

        let completed = get_with_tool(&tool, "thread-a", &task_id).await;
        assert_eq!(completed.status, TOOL_TASK_COMPLETED);
        assert_eq!(completed.success, Some(true));
        assert_eq!(completed.result_preview.as_deref(), Some("start\nend"));
        assert_eq!(completed.recent_output, vec!["start", "end"]);
        let late = task_operation(&tool, "thread-a", &task_id, "cancel").await;
        assert_eq!(late["success"], false);
    }

    #[tokio::test]
    async fn cancelling_a_running_task_reports_operation_success() {
        let manager = ToolTaskManager::load(temp_data_dir("tool-cancel")).unwrap();
        let tool = ToolTasksTool::new(manager.clone());
        let id = manager
            .start(
                "thread".into(),
                "run".into(),
                "call".into(),
                "bash".into(),
                serde_json::json!({}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        manager.promote_to_background(&id, true).await.unwrap();
        for action in ["cancel", "get"] {
            let result = task_operation(&tool, "thread", &id, action).await;
            assert!(crate::tool_pretty::tool_success(&result.to_string()));
            assert_eq!(result["task_success"], false);
            assert_eq!(result["status"], TOOL_TASK_CANCELLED);
        }
    }

    #[tokio::test]
    async fn tool_get_uses_outer_thread_id_from_context_metadata() {
        let manager = Arc::new(ToolTaskManager::load(temp_data_dir("tool-get-outer")).unwrap());
        let tool = ToolTasksTool::new(Arc::clone(&manager));
        let task_id = manager
            .start(
                "outer-thread".to_string(),
                "run-a".to_string(),
                "call-a".to_string(),
                "bash".to_string(),
                serde_json::json!({"command": "sleep 25"}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        manager.promote_to_background(&task_id, true).await.unwrap();

        let result = tool
            .execute(
                serde_json::json!({"action": "get", "task_id": task_id}),
                None,
                tool_context_with_outer_thread("inner-agent-thread", "outer-thread"),
            )
            .await
            .expect("tool_tasks get should succeed");
        let ToolResult::Output(mut stream) = result else {
            panic!("expected tool output");
        };
        let output = match stream.next().await {
            Some(ToolOutput::Result(content)) => content.text_content(),
            other => panic!("expected text output, got {other:?}"),
        };
        let record: ToolTaskRecord =
            serde_json::from_str(&output).expect("outer-thread task should be visible");
        assert_eq!(record.task_id, task_id);
        assert_eq!(record.thread_id, "outer-thread");
        assert_eq!(record.status, TOOL_TASK_RUNNING);
    }

    #[tokio::test]
    async fn output_is_persisted_only_when_task_finishes() {
        let dir = temp_data_dir("output-boundary");
        let manager = ToolTaskManager::load(&dir).unwrap();
        let task_id = manager
            .start(
                "thread-a".to_string(),
                "run-a".to_string(),
                "call-a".to_string(),
                "bash".to_string(),
                serde_json::json!({}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        manager
            .promote_to_background(&task_id, false)
            .await
            .unwrap();

        manager.append_output(&task_id, "cached output").await;
        let before_finish = ToolTaskManager::load(&dir).unwrap();
        assert!(before_finish
            .get(&task_id)
            .await
            .unwrap()
            .recent_output
            .is_empty());

        manager
            .finish(&task_id, true, 10, "done".to_string())
            .await
            .unwrap();
        let after_finish = ToolTaskManager::load(&dir).unwrap();
        assert_eq!(
            after_finish.get(&task_id).await.unwrap().recent_output,
            vec!["cached output"]
        );
    }

    #[tokio::test]
    async fn persistence_keeps_only_the_newest_completed_tasks() {
        let dir = temp_data_dir("retention");
        let manager = ToolTaskManager::load(&dir).unwrap();
        // Create and finish MAX_COMPLETED_TASKS + 1 tasks
        for index in 0..=MAX_COMPLETED_TASKS {
            let task_id = manager
                .start(
                    "thread-a".to_string(),
                    "run-a".to_string(),
                    format!("call-{index}"),
                    "bash".to_string(),
                    serde_json::json!({}),
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            manager
                .promote_to_background(&task_id, false)
                .await
                .unwrap();
            manager
                .finish(&task_id, true, 1, format!("result-{index}"))
                .await;
        }
        // Reload to trigger pruning
        let manager = ToolTaskManager::load(&dir).unwrap();
        let tasks = manager.list(Some("thread-a")).await;
        assert_eq!(tasks.len(), MAX_COMPLETED_TASKS);
        // The oldest task should have been pruned
        assert!(manager.get(&tasks.last().unwrap().task_id).await.is_some());
    }

    #[tokio::test]
    async fn concurrent_finishes_persist_the_latest_combined_state() {
        let dir = temp_data_dir("concurrent-finish");
        let manager = ToolTaskManager::load(&dir).unwrap();
        let first = manager
            .start(
                "thread-a".to_string(),
                "run-a".to_string(),
                "call-a".to_string(),
                "bash".to_string(),
                serde_json::json!({}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let second = manager
            .start(
                "thread-a".to_string(),
                "run-a".to_string(),
                "call-b".to_string(),
                "bash".to_string(),
                serde_json::json!({}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        manager.promote_to_background(&first, false).await.unwrap();
        manager.promote_to_background(&second, false).await.unwrap();

        tokio::join!(
            manager.finish(&first, true, 1, "first".to_string()),
            manager.finish(&second, true, 1, "second".to_string()),
        );

        let reloaded = ToolTaskManager::load(&dir).unwrap();
        assert_eq!(
            reloaded.get(&first).await.unwrap().status,
            TOOL_TASK_COMPLETED
        );
        assert_eq!(
            reloaded.get(&second).await.unwrap().status,
            TOOL_TASK_COMPLETED
        );
    }

    #[tokio::test]
    async fn load_marks_running_tasks_cancelled_after_restart() {
        let dir = temp_data_dir("restart");
        let manager = ToolTaskManager::load(&dir).unwrap();
        let task_id = manager
            .start(
                "thread-a".to_string(),
                "run-a".to_string(),
                "call-a".to_string(),
                "bash".to_string(),
                serde_json::json!({"command": "sleep 60"}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        manager
            .promote_to_background(&task_id, false)
            .await
            .unwrap();
        drop(manager);

        let reloaded = ToolTaskManager::load(&dir).unwrap();
        let task = reloaded.get(&task_id).await.unwrap();
        assert_eq!(task.status, TOOL_TASK_CANCELLED);
        assert_eq!(task.success, Some(false));
        assert_eq!(
            task.message.as_deref(),
            Some("cancelled because remi-cat restarted")
        );
        assert!(!reloaded.is_thread_running("thread-a").await);
    }

    #[tokio::test]
    async fn finish_does_not_override_cancelled_task() {
        let manager = ToolTaskManager::load(temp_data_dir("cancel-finish")).unwrap();
        let task_id = manager
            .start(
                "thread-a".to_string(),
                "run-a".to_string(),
                "call-a".to_string(),
                "bash".to_string(),
                serde_json::json!({}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        manager.promote_to_background(&task_id, true).await.unwrap();

        manager.cancel(&task_id).await.unwrap();
        let finished = manager
            .finish(&task_id, true, 10, "late result".to_string())
            .await
            .unwrap();

        assert_eq!(finished.status, TOOL_TASK_CANCELLED);
        assert_eq!(finished.result_preview, None);
        assert_eq!(
            manager.get(&task_id).await.unwrap().status,
            TOOL_TASK_CANCELLED
        );
    }

    #[tokio::test]
    async fn enable_completion_notification_replays_already_completed_task() {
        let manager = ToolTaskManager::load(temp_data_dir("late-enable")).unwrap();
        let mut completed_rx = manager.subscribe_completed("thread-a").await;
        let task_id = manager
            .start(
                "thread-a".to_string(),
                "run-a".to_string(),
                "call-a".to_string(),
                "bash".to_string(),
                serde_json::json!({"command": "sleep 10"}),
                CancellationToken::new(),
            )
            .await
            .unwrap();

        manager
            .finish(&task_id, true, 10_000, "done".to_string())
            .await
            .unwrap();
        let replayed = manager
            .enable_completion_notification(&task_id)
            .await
            .expect("completed task should be returned");

        assert_eq!(replayed.task_id, task_id);
        let completed = completed_rx.recv().await.unwrap();
        assert_eq!(completed.task_id, task_id);
        assert_eq!(completed.status, TOOL_TASK_COMPLETED);
    }

    #[tokio::test]
    async fn completion_notification_claim_is_idempotent() {
        let manager = ToolTaskManager::load(temp_data_dir("claim")).unwrap();
        let mut completed_rx = manager.subscribe_completed("thread-a").await;
        let task_id = manager
            .start(
                "thread-a".to_string(),
                "run-a".to_string(),
                "call-a".to_string(),
                "bash".to_string(),
                serde_json::json!({"command": "sleep 10"}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        manager.promote_to_background(&task_id, true).await.unwrap();
        manager.enable_completion_notification(&task_id).await;
        manager
            .finish(&task_id, true, 10_000, "done".to_string())
            .await
            .unwrap();

        assert!(manager.claim_completion_notification(&task_id).await);
        assert!(!manager.claim_completion_notification(&task_id).await);
        assert!(manager
            .claim_pending_completion_notification("thread-a")
            .await
            .is_none());
        assert_eq!(completed_rx.recv().await.unwrap().task_id, task_id);
    }

    #[tokio::test]
    async fn restart_does_not_replay_historical_completion_notification() {
        let dir = temp_data_dir("restart-notification");
        let manager = ToolTaskManager::load(&dir).unwrap();
        let task_id = manager
            .start(
                "thread-a".to_string(),
                "run-a".to_string(),
                "call-a".to_string(),
                "bash".to_string(),
                serde_json::json!({}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        manager.promote_to_background(&task_id, true).await.unwrap();
        manager.enable_completion_notification(&task_id).await;
        manager
            .finish(&task_id, true, 10, "done".to_string())
            .await
            .unwrap();
        drop(manager);

        let reloaded = ToolTaskManager::load(&dir).unwrap();
        assert!(reloaded
            .claim_pending_completion_notification("thread-a")
            .await
            .is_none());
        assert!(!reloaded.claim_completion_notification(&task_id).await);
    }

    #[test]
    fn legacy_record_defaults_to_background() {
        let record: ToolTaskRecord = serde_json::from_value(serde_json::json!({
            "task_id": "legacy",
            "thread_id": "thread-a",
            "run_id": "run-a",
            "tool_call_id": "call-a",
            "tool_name": "bash",
            "args": {},
            "status": "completed",
            "started_at": "2026-07-09T00:00:00Z"
        }))
        .unwrap();

        assert!(record.background);
    }

    #[tokio::test]
    async fn foreground_records_are_hidden_from_background_list_but_restored_in_timeline() {
        let manager = ToolTaskManager::load(temp_data_dir("foreground-cleanup")).unwrap();
        let task_id = manager
            .start(
                "thread-a".to_string(),
                "run-a".to_string(),
                "call-a".to_string(),
                "bash".to_string(),
                serde_json::json!({"command": "true"}),
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(manager.list(Some("thread-a")).await.is_empty());
        manager.remove_foreground(&task_id).await;
        manager.finish(&task_id, true, 1, "ok".to_string()).await;
        assert!(manager.list(Some("thread-a")).await.is_empty());
        let restored = ToolTaskManager::load_store_dir(manager.store_dir.clone()).unwrap();
        assert_eq!(restored.list_session_timeline("thread-a").await.len(), 1);
        assert_eq!(
            restored.get(&task_id).await.unwrap().status,
            TOOL_TASK_COMPLETED
        );
    }

    #[tokio::test]
    async fn session_list_keeps_all_running_and_latest_five_finished() {
        let manager = ToolTaskManager::load(temp_data_dir("session-summary")).unwrap();
        for index in 0..2 {
            let task_id = manager
                .start(
                    "thread-a".to_string(),
                    "run-a".to_string(),
                    format!("running-{index}"),
                    "bash".to_string(),
                    serde_json::json!({"index": index}),
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            manager
                .promote_to_background(&task_id, false)
                .await
                .unwrap();
        }
        for index in 0..7 {
            let task_id = manager
                .start(
                    "thread-a".to_string(),
                    "run-a".to_string(),
                    format!("finished-{index}"),
                    "bash".to_string(),
                    serde_json::json!({"index": index}),
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            manager
                .promote_to_background(&task_id, false)
                .await
                .unwrap();
            manager
                .finish(&task_id, true, index, format!("result-{index}"))
                .await;
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }

        let tasks = manager.list_session_background("thread-a").await;
        assert_eq!(tasks.len(), 7);
        assert_eq!(
            tasks
                .iter()
                .filter(|task| task.status == TOOL_TASK_RUNNING)
                .count(),
            2
        );
        assert_eq!(
            tasks
                .iter()
                .filter(|task| task.status != TOOL_TASK_RUNNING)
                .count(),
            5
        );
        assert!(tasks.iter().all(|task| task.thread_id == "thread-a"));
    }

    #[tokio::test]
    async fn colliding_legacy_thread_names_migrate_to_distinct_files() {
        let dir = temp_data_dir("thread-hash");
        let legacy_path = dir.join(STORE_DIR).join("team_a.json");
        let legacy = ToolTaskStore {
            older_output: HashMap::new(),
            tasks: HashMap::from([
                (
                    "task-slash".to_string(),
                    stored_task("task-slash", "team/a"),
                ),
                (
                    "task-colon".to_string(),
                    stored_task("task-colon", "team:a"),
                ),
            ]),
        };
        save_store(&legacy_path, &legacy).unwrap();

        let reloaded = ToolTaskManager::load(&dir).unwrap();
        assert_eq!(reloaded.list(Some("team/a")).await.len(), 1);
        assert_eq!(reloaded.list(Some("team:a")).await.len(), 1);
        assert_ne!(
            thread_store_path(&dir, "team/a"),
            thread_store_path(&dir, "team:a")
        );
        assert!(!legacy_path.exists());
    }
}
