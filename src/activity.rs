use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf, MAIN_SEPARATOR};
use std::time::{SystemTime, UNIX_EPOCH};

const SECONDS_PER_DAY: u64 = 86_400;

const AGY_ROOT_FILES: &[&str] = &[
    "conversation_summaries.db",
    "conversation_summaries.db-wal",
    "jetbox_summaries_proto.pb",
    "agyhub_summaries_proto.pb",
];

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

impl FileStamp {
    fn from_meta(meta: &Metadata) -> Self {
        Self {
            modified: meta.modified().ok(),
            len: meta.len(),
        }
    }
}

#[derive(Default)]
struct WatchState {
    root: Option<PathBuf>,
    initialized: bool,
    stamps: HashMap<u64, FileStamp>,
    scratch: HashMap<u64, FileStamp>,
}

impl WatchState {
    fn reset(&mut self) {
        self.root = None;
        self.initialized = false;
        self.stamps.clear();
    }

    fn update(
        &mut self,
        root: Option<&Path>,
        enabled: bool,
        scan: impl FnOnce(&Path, &mut HashMap<u64, FileStamp>),
    ) -> bool {
        let Some(root) = root.filter(|_| enabled) else {
            self.reset();
            return false;
        };

        if self.root.as_deref() != Some(root) {
            self.reset();
            self.root = Some(root.to_path_buf());
        }

        self.scratch.clear();
        scan(root, &mut self.scratch);

        if !self.initialized {
            self.initialized = true;
            std::mem::swap(&mut self.stamps, &mut self.scratch);
            return false;
        }

        let active = self
            .scratch
            .iter()
            .any(|(key, stamp)| self.stamps.get(key) != Some(stamp));
        std::mem::swap(&mut self.stamps, &mut self.scratch);
        active
    }
}

#[derive(Default)]
pub struct Activity {
    codex: WatchState,
    agy: WatchState,
}

impl Activity {
    pub fn sample(&mut self, agy_dir: Option<&Path>, enabled: [bool; 2]) -> [bool; 2] {
        let codex_dir = enabled[0].then(codex_home).flatten();
        self.sample_with(codex_dir.as_deref(), agy_dir, enabled, SystemTime::now())
    }

    fn sample_with(
        &mut self,
        codex_dir: Option<&Path>,
        agy_dir: Option<&Path>,
        enabled: [bool; 2],
        now: SystemTime,
    ) -> [bool; 2] {
        let codex = self.codex.update(codex_dir, enabled[0], |root, out| {
            scan_codex(root, now, out);
        });
        let agy = self.agy.update(agy_dir, enabled[1], scan_agy);
        [codex, agy]
    }
}

fn codex_home() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    dirs::home_dir().map(|home| home.join(".codex"))
}

fn scan_codex(codex_dir: &Path, now: SystemTime, out: &mut HashMap<u64, FileStamp>) {
    let Ok(elapsed) = now.duration_since(UNIX_EPOCH) else {
        return;
    };
    let utc_days = (elapsed.as_secs() / SECONDS_PER_DAY) as i64;
    let sessions_dir = codex_dir.join("sessions");

    // Check UTC yesterday, today, and tomorrow to cover any local/UTC offset and midnight rollover.
    for delta in [-1_i64, 0, 1] {
        let (y, m, d) = civil_from_days(utc_days + delta);
        let day_dir = sessions_dir.join(format!(
            "{y:04}{MAIN_SEPARATOR}{m:02}{MAIN_SEPARATOR}{d:02}"
        ));
        let Ok(entries) = fs::read_dir(&day_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !is_codex_rollout(&name) {
                continue;
            }
            // Directory listings on NTFS can lag behind a long-lived writer.
            let Ok(meta) = fs::metadata(entry.path()) else {
                continue;
            };
            if meta.is_file() {
                out.insert(hash_key((y, m, d, &name)), FileStamp::from_meta(&meta));
            }
        }
    }
}

fn scan_agy(agy_dir: &Path, out: &mut HashMap<u64, FileStamp>) {
    for &file in AGY_ROOT_FILES {
        if let Ok(meta) = fs::metadata(agy_dir.join(file)) {
            if meta.is_file() {
                out.insert(hash_key((0_u8, file)), FileStamp::from_meta(&meta));
            }
        }
    }

    let Ok(entries) = fs::read_dir(agy_dir.join("conversations")) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !is_agy_conversation_file(&name) {
            continue;
        }
        let Ok(meta) = fs::metadata(entry.path()) else {
            continue;
        };
        if meta.is_file() {
            out.insert(hash_key((1_u8, &name)), FileStamp::from_meta(&meta));
        }
    }
}

fn is_codex_rollout(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|s| s.starts_with("rollout-") && s.ends_with(".jsonl"))
}

fn is_agy_conversation_file(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|s| s.ends_with(".pb") || s.ends_with(".db") || s.ends_with(".db-wal"))
}

fn hash_key<T: Hash>(value: T) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01 UTC).
fn civil_from_days(days_since_epoch: i64) -> (i32, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "quota_activity_test_{label}_{}_{}",
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn utc_time(days_since_epoch: u64, secs_in_day: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(days_since_epoch * SECONDS_PER_DAY + secs_in_day)
    }

    fn append_bytes(path: &Path, bytes: &[u8]) {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("open test file");
        f.write_all(bytes).expect("write test bytes");
    }

    #[test]
    fn civil_from_days_handles_epoch_and_leap_years() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(19_783), (2024, 3, 1));
        assert_eq!(civil_from_days(20_818), (2026, 12, 31));
        assert_eq!(civil_from_days(20_819), (2027, 1, 1));
    }

    #[test]
    fn codex_detects_writes_across_day_window_without_rollover_false_positive() {
        let root = TempDir::new("codex");
        // Day 20805 = 2026-12-18
        let prev_day = root.path().join("sessions/2026/12/17");
        let curr_day = root.path().join("sessions/2026/12/18");
        let next_day = root.path().join("sessions/2026/12/19");
        fs::create_dir_all(&prev_day).unwrap();
        fs::create_dir_all(&curr_day).unwrap();
        fs::create_dir_all(&next_day).unwrap();

        let prev_file = prev_day.join("rollout-2026-12-17T23-59-00.jsonl");
        let curr_file = curr_day.join("rollout-2026-12-18T09-00-00.jsonl");
        let next_file = next_day.join("rollout-2026-12-19T00-01-00.jsonl");
        let ignored_zst = curr_day.join("rollout-2026-12-18T08-00-00.jsonl.zst");
        append_bytes(&prev_file, b"a\n");
        append_bytes(&curr_file, b"b\n");
        append_bytes(&ignored_zst, b"z\n");

        let mut activity = Activity::default();
        let t_day = utc_time(20_805, 43_200);

        // First sample establishes baseline without false positive.
        assert_eq!(
            activity.sample_with(Some(root.path()), None, [true, false], t_day),
            [false, false]
        );
        // No changes -> idle.
        assert_eq!(
            activity.sample_with(Some(root.path()), None, [true, false], t_day),
            [false, false]
        );
        // Ignored archive file change does not trigger.
        append_bytes(&ignored_zst, b"more\n");
        assert_eq!(
            activity.sample_with(Some(root.path()), None, [true, false], t_day),
            [false, false]
        );
        // Write to today's rollout triggers.
        append_bytes(&curr_file, b"line2\n");
        assert_eq!(
            activity.sample_with(Some(root.path()), None, [true, false], t_day),
            [true, false]
        );
        // Next sample without writes is idle again.
        assert_eq!(
            activity.sample_with(Some(root.path()), None, [true, false], t_day),
            [false, false]
        );
        // Cross-day (UTC+14 local tomorrow) rollout creation triggers.
        append_bytes(&next_file, b"new\n");
        assert_eq!(
            activity.sample_with(Some(root.path()), None, [true, false], t_day),
            [true, false]
        );
        // Midnight rollover drops 2026-12-17 from the 3-day window without false positive.
        let t_next_day = utc_time(20_806, 5);
        assert_eq!(
            activity.sample_with(Some(root.path()), None, [true, false], t_next_day),
            [false, false]
        );
    }

    #[test]
    fn agy_detects_session_files_and_ignores_tokens_and_shm() {
        let root = TempDir::new("agy");
        let conv_dir = root.path().join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();

        let token = root.path().join("antigravity-oauth-token");
        let summaries = root.path().join("conversation_summaries.db");
        let summaries_wal = root.path().join("conversation_summaries.db-wal");
        let conv_pb = conv_dir.join("abc.pb");
        let conv_db = conv_dir.join("def.db");
        let conv_wal = conv_dir.join("def.db-wal");
        let conv_shm = conv_dir.join("def.db-shm");

        append_bytes(&token, b"secret");
        append_bytes(&summaries, b"db");
        append_bytes(&conv_pb, b"pb");
        append_bytes(&conv_db, b"db");
        append_bytes(&conv_shm, b"shm");

        let mut activity = Activity::default();
        let now = utc_time(20_805, 0);

        // Baseline sample.
        assert_eq!(
            activity.sample_with(None, Some(root.path()), [false, true], now),
            [false, false]
        );
        // Token and -shm changes are ignored.
        append_bytes(&token, b"updated");
        append_bytes(&conv_shm, b"updated");
        assert_eq!(
            activity.sample_with(None, Some(root.path()), [false, true], now),
            [false, false]
        );
        // conversations/*.pb change triggers.
        append_bytes(&conv_pb, b"1");
        assert_eq!(
            activity.sample_with(None, Some(root.path()), [false, true], now),
            [false, true]
        );
        // conversations/*.db-wal creation triggers.
        append_bytes(&conv_wal, b"wal");
        assert_eq!(
            activity.sample_with(None, Some(root.path()), [false, true], now),
            [false, true]
        );
        // conversation_summaries.db-wal creation triggers.
        append_bytes(&summaries_wal, b"wal");
        assert_eq!(
            activity.sample_with(None, Some(root.path()), [false, true], now),
            [false, true]
        );
        // Idle when unchanged.
        assert_eq!(
            activity.sample_with(None, Some(root.path()), [false, true], now),
            [false, false]
        );
    }

    #[test]
    fn re_enable_does_not_false_positive() {
        let codex = TempDir::new("reenable_codex");
        let agy = TempDir::new("reenable_agy");
        let day_dir = codex.path().join("sessions/2026/12/18");
        let conv_dir = agy.path().join("conversations");
        fs::create_dir_all(&day_dir).unwrap();
        fs::create_dir_all(&conv_dir).unwrap();

        let rollout = day_dir.join("rollout-1.jsonl");
        let conv = conv_dir.join("sess.db");
        append_bytes(&rollout, b"1\n");
        append_bytes(&conv, b"1");

        let mut activity = Activity::default();
        let now = utc_time(20_805, 100);

        assert_eq!(
            activity.sample_with(Some(codex.path()), Some(agy.path()), [true, true], now),
            [false, false]
        );

        // Disable both providers.
        assert_eq!(
            activity.sample_with(Some(codex.path()), Some(agy.path()), [false, false], now),
            [false, false]
        );

        // Mutate files while disabled.
        append_bytes(&rollout, b"2\n");
        append_bytes(&conv, b"2");

        // Re-enable: first sample re-establishes baseline and must not report activity.
        assert_eq!(
            activity.sample_with(Some(codex.path()), Some(agy.path()), [true, true], now),
            [false, false]
        );

        // Subsequent write is detected normally.
        append_bytes(&rollout, b"3\n");
        assert_eq!(
            activity.sample_with(Some(codex.path()), Some(agy.path()), [true, true], now),
            [true, false]
        );
    }
}
