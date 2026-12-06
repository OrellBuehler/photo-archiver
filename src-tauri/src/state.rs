use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use sqlx::SqlitePool;

use crate::imaging::ArchiveFormat;
use crate::models::AppSettings;

pub struct Settings {
    pub source_dir: Option<PathBuf>,
    pub output_dir: Option<PathBuf>,
    pub thumbnail_size: u32,
    pub archive_format: ArchiveFormat,
}

pub struct AppState {
    pub db: SqlitePool,
    pub settings: Mutex<Settings>,
    pub data_dir: PathBuf,
    pub running: AtomicBool,
    pub cancel: AtomicBool,
    pub current_task: Mutex<Option<i64>>,
    /// Images the running task still has to touch — off limits to manual edits.
    pub busy: Mutex<HashSet<i64>>,
    /// Caps how many thumbnails are decoded at once: each one loads a full scan.
    pub thumb_slots: tokio::sync::Semaphore,
}

impl AppState {
    /// Snapshot the source dir without holding the lock across awaits.
    pub fn source_dir(&self) -> Option<PathBuf> {
        self.settings.lock().unwrap().source_dir.clone()
    }

    /// Configured output dir, or a default under the app data dir.
    pub fn output_dir(&self) -> PathBuf {
        self.settings
            .lock()
            .unwrap()
            .output_dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("output"))
    }

    pub fn thumbnail_size(&self) -> u32 {
        self.settings.lock().unwrap().thumbnail_size
    }

    pub fn archive_format(&self) -> ArchiveFormat {
        self.settings.lock().unwrap().archive_format
    }

    pub fn settings_dto(&self) -> AppSettings {
        let s = self.settings.lock().unwrap();
        // Derive the output dir from this same guard — calling self.output_dir()
        // here would re-lock the non-reentrant mutex and deadlock.
        let output_dir = s
            .output_dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("output"));
        AppSettings {
            source_dir: s
                .source_dir
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            output_dir: Some(output_dir.to_string_lossy().into_owned()),
            thumbnail_size: s.thumbnail_size,
            archive_format: s.archive_format.as_str().to_string(),
        }
    }

    pub fn thumbnails_dir(&self) -> PathBuf {
        self.data_dir.join("thumbnails")
    }

    pub fn models_dir(&self) -> PathBuf {
        self.data_dir.join(".models")
    }

    /// Try to claim the single pipeline slot. Returns false if one is running.
    pub fn try_start(&self, task_id: i64) -> bool {
        if self
            .running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        self.cancel.store(false, Ordering::SeqCst);
        *self.current_task.lock().unwrap() = Some(task_id);
        true
    }

    pub fn set_busy(&self, ids: &[i64]) {
        *self.busy.lock().unwrap() = ids.iter().copied().collect();
    }

    pub fn release(&self, id: i64) {
        self.busy.lock().unwrap().remove(&id);
    }

    pub fn is_busy(&self, id: i64) -> bool {
        self.busy.lock().unwrap().contains(&id)
    }

    pub fn finish(&self) {
        self.busy.lock().unwrap().clear();
        self.running.store(false, Ordering::SeqCst);
        self.cancel.store(false, Ordering::SeqCst);
        *self.current_task.lock().unwrap() = None;
    }

    pub fn request_cancel(&self, task_id: i64) -> bool {
        if *self.current_task.lock().unwrap() == Some(task_id) {
            self.cancel.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
}
