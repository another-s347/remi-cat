//! Bounded, profile-local state for exact command matches. The on-disk keys
//! are scoped digests, never raw arguments, wildcard patterns or prefixes.
use super::*;
use fs2::FileExt;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};

const MAX_ENTRIES: usize = 1024;
const FILE: &str = "shell-approval-learned.json";

#[derive(Default, Serialize, Deserialize)]
struct Counts {
    tool: String,
    seen: u64,
    #[serde(alias = "low")]
    safe: u64,
    #[serde(default)]
    risky: u64,
    #[serde(alias = "consecutive_low")]
    consecutive_safe: u64,
    active: bool,
}

type Report = BTreeMap<String, Counts>;

fn read(dir: &Path) -> anyhow::Result<Report> {
    match fs::read(dir.join(FILE)) {
        Ok(data) => Ok(serde_json::from_slice(&data)?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Report::new()),
        Err(err) => Err(err.into()),
    }
}

#[derive(Default)]
pub(super) struct LearnedRules {
    dir: PathBuf,
    threshold: u32,
    active: Arc<RwLock<HashSet<String>>>,
}

fn eligible(c: &Counts, threshold: u32) -> bool {
    threshold >= 2
        && c.consecutive_safe >= u64::from(threshold)
        && c.consecutive_safe <= c.safe
        && c.safe <= c.seen
}

fn active_keys(report: Report, threshold: u32) -> HashSet<String> {
    report
        .into_iter()
        .filter(|(_, c)| c.active && eligible(c, threshold))
        .map(|(key, _)| key)
        .collect()
}

impl LearnedRules {
    pub(super) fn load(dir: &Path, threshold: u32) -> Self {
        if threshold < 2 {
            return Self::default();
        }
        let report = read(dir).unwrap_or_else(|_| {
            tracing::warn!("ignoring unreadable learned shell rules");
            Report::new()
        });
        let active = active_keys(report, threshold);
        Self {
            dir: dir.into(),
            threshold,
            active: Arc::new(RwLock::new(active)),
        }
    }

    pub(super) fn enabled(&self) -> bool {
        self.threshold >= 2
    }

    pub(super) fn contains(&self, key: &str) -> bool {
        self.active.read().is_ok_and(|keys| keys.contains(key))
    }

    pub(super) async fn record(&self, key: String, tool: &str, review: &ToolRiskReview) {
        let dir = self.dir.clone();
        let threshold = self.threshold;
        let risk = review.risk;
        let safe = risk == ToolRiskLevel::Safe && !review.requires_human_approval;
        // A learned shortcut would lose the per-call display decision.
        let learnable = safe && review.decision != Some(ModelDecision::AllowRedacted);
        let tool = tool.to_string();
        let cache = Arc::clone(&self.active);
        let result = tokio::task::spawn_blocking(move || {
            fs::create_dir_all(&dir)?;
            let lock = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(dir.join("shell-approval-learned.lock"))?;
            lock.lock_exclusive()?;
            let mut report = read(&dir)?;
            if report.len() >= MAX_ENTRIES && !report.contains_key(&key) {
                if let Some(k) = report
                    .iter()
                    .min_by_key(|(_, c)| (c.active, c.seen))
                    .map(|(k, _)| k.clone())
                {
                    report.remove(&k);
                }
            }
            let c = report.entry(key.clone()).or_default();
            c.tool = tool;
            c.seen = c.seen.saturating_add(1);
            let counter = if safe { &mut c.safe } else { &mut c.risky };
            *counter = counter.saturating_add(1);
            c.consecutive_safe = if learnable {
                c.consecutive_safe.saturating_add(1)
            } else {
                0
            };
            c.active = eligible(c, threshold);
            if c.active {
                tracing::info!(key, threshold, "shell_approval.learned");
            }
            let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
            serde_json::to_writer_pretty(tmp.as_file_mut(), &report)?;
            tmp.persist(dir.join(FILE))?;
            // Publish while still holding the file lock so concurrent model
            // completions cannot replace a newer decision with an older one.
            if let Ok(mut active) = cache.write() {
                *active = active_keys(report, threshold);
            }
            Ok::<_, anyhow::Error>(())
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            if let Ok(mut active) = self.active.write() {
                active.clear();
            }
            tracing::warn!("could not update learned shell rules");
        }
    }
}
