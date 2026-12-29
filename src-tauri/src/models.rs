use serde::{Deserialize, Serialize};
use sqlx::FromRow;

use crate::dates::{PhotoDate, Precision};
use crate::people::People;
use crate::places::Place;

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct ImageRecord {
    pub id: i64,
    pub source_path: String,
    pub filename: String,
    pub scan_id: Option<String>,
    pub file_size: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub year: Option<i64>,
    pub month: Option<i64>,
    /// `exact`, `circa` or `decade`; see `dates::Precision`.
    pub date_precision: String,
    pub title: Option<String>,
    /// What the photo shows; written to the archive copy's metadata.
    pub caption: Option<String>,
    pub status: String,
    pub organized_path: Option<String>,
    pub enhanced_path: Option<String>,
    pub thumbnail_path: Option<String>,
    pub phash: Option<String>,
    pub folder: Option<String>,
    pub history_pos: i64,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// The scan this photo was cut from, when it came from a scan with several.
    pub parent_id: Option<i64>,
    /// Which photo of that scan it is, counting from 1.
    pub split_index: Option<i64>,
    /// Where it sits on that scan: a `PartCut` as JSON.
    pub split_region: Option<String>,
    /// The cut-out that stands in for a scan file, relative to the archive folder.
    pub base_path: Option<String>,
    /// How many photos were cut from this one; above 0 it is a split scan.
    pub parts: i64,
    /// The print this is the back of; such a photo is shown with its front only.
    pub back_of: Option<i64>,
    /// The scan that is the back of this print.
    pub back_id: Option<i64>,
    /// Quarter turns clockwise a back is shown and filed turned by.
    pub turn: i64,
    /// Who is on the photo, in the spelling first typed.
    #[sqlx(try_from = "Option<String>")]
    pub people: People,
    /// Where the photo was taken: the name of its place, and what is known of it.
    pub place: Option<String>,
    pub place_lat: Option<f64>,
    pub place_lon: Option<f64>,
    pub place_city: Option<String>,
    pub place_state: Option<String>,
    pub place_country: Option<String>,
    /// How the photo came out, `good` or `redo`, said by whoever checked it as it
    /// is now; none until then, and again once the picture changes.
    pub review: Option<String>,
}

/// What a check of a photo came to.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Review {
    Good,
    Redo,
}

impl Review {
    pub fn as_str(self) -> &'static str {
        match self {
            Review::Good => "good",
            Review::Redo => "redo",
        }
    }
}

impl ImageRecord {
    pub fn date(&self) -> PhotoDate {
        PhotoDate::new(
            self.year,
            self.month,
            Precision::parse(&self.date_precision),
        )
    }

    pub fn place(&self) -> Option<Place> {
        Some(Place {
            name: self.place.clone()?,
            lat: self.place_lat,
            lon: self.place_lon,
            city: self.place_city.clone(),
            state: self.place_state.clone(),
            country: self.place_country.clone(),
        })
    }
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct ImageFilters {
    /// Photos dated to this year, exactly or circa.
    pub year: Option<i64>,
    /// Photos dated to the decade starting this year.
    pub decade: Option<i64>,
    pub month: Option<i64>,
    pub status: Option<String>,
    pub step: Option<String>,
    pub folder: Option<String>,
    /// Photos this person is on, by any spelling that is the same person.
    pub person: Option<String>,
    /// Photos taken at this place, by any spelling that is the same place.
    pub place: Option<String>,
    pub search: Option<String>,
    pub year_unknown: bool,
    /// `newest` (default), `oldest`, `changed` or `name`.
    pub sort: Option<String>,
    /// Only the scans that were split, which every other list leaves out.
    pub split: bool,
    /// Only the photos cut from this scan.
    pub parent: Option<i64>,
    /// Photos marked `good` or `redo`, or the filed ones nobody has checked: `todo`.
    pub review: Option<String>,
    /// Only these photos.
    pub ids: Option<Vec<i64>>,
}

#[derive(Debug, Serialize)]
pub struct ImageListResponse {
    pub images: Vec<ImageRecord>,
    pub total: i64,
    pub page: i64,
    pub per_page: i64,
}

#[derive(Debug, Serialize)]
pub struct FilterCountItem {
    pub value: String,
    pub count: i64,
}

#[derive(Debug, Serialize)]
pub struct FilterCounts {
    pub years: Vec<FilterCountItem>,
    pub months: Vec<FilterCountItem>,
    pub statuses: Vec<FilterCountItem>,
    /// The filed photos by what their check came to: `good`, `redo` or `todo`.
    pub reviews: Vec<FilterCountItem>,
    pub steps: Vec<FilterCountItem>,
    pub folders: Vec<FilterCountItem>,
    /// Everyone on a photo, the most photographed first.
    pub people: Vec<FilterCountItem>,
    /// Every place a photo was taken at, the most photographed first.
    pub places: Vec<FilterCountItem>,
    pub total: i64,
    /// Scans that were split into photos; they are not part of any other count.
    pub split_scans: i64,
}

/// A crop rectangle as fractions of the working image: its top-left corner,
/// width and height. See `imaging::crop_by_hand` for the frame it is measured in.
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct CropRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// A photo's place on a scan, as the editor shows it: the middle `(x, y)` and the
/// sides `w` and `h` in units of the scan's width (so a scan is 1 wide and
/// `height / width` tall, and a turn keeps its shape), and the `angle` the
/// rectangle is turned clockwise by, in degrees.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Region {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub angle: f64,
}

/// A `Region` as it was cut: with a little of the scanner bed around it, in the
/// same units, so the cut can be made again exactly.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PartCut {
    #[serde(flatten)]
    pub region: Region,
    pub margin: f64,
}

/// A region found on a scan. `confident` says it looks like a whole print: big
/// enough and rectangular.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Found {
    pub region: Region,
    pub confident: bool,
}

/// What detection saw: the scan's size as it is shown, and the prints on it.
#[derive(Debug, Clone, Serialize)]
pub struct Detection {
    pub width: u32,
    pub height: u32,
    pub regions: Vec<Found>,
}

/// The answer to undoing a split. When some photos were worked on, nothing
/// happens until the caller asks again with `force`.
#[derive(Debug, Clone, Serialize)]
pub struct Rejoin {
    pub rejoined: bool,
    pub photos: i64,
    pub edited: i64,
}

/// One entry of an image's undo stack (`seq` 1.. — the base copy is implicit).
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct TimelineStep {
    pub seq: i64,
    pub label: String,
    pub created_at: String,
    /// False once its stored copy was cleared: it can no longer be gone back to.
    pub available: bool,
}

/// The undo stack plus the active position: steps with `seq > pos` are undone.
#[derive(Debug, Clone, Serialize)]
pub struct ImageTimeline {
    pub pos: i64,
    pub steps: Vec<TimelineStep>,
    pub base_available: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppSettings {
    pub source_dir: Option<String>,
    pub output_dir: Option<String>,
    pub thumbnail_size: u32,
    pub archive_format: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct TaskRecord {
    pub id: i64,
    pub status: String,
    pub steps: String,
    pub total_images: i64,
    pub completed_images: i64,
    pub failed_images: i64,
    pub error_message: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskOut {
    pub id: i64,
    pub status: String,
    pub steps: Vec<String>,
    pub total_images: i64,
    pub completed_images: i64,
    pub failed_images: i64,
    pub error_message: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
}

impl From<TaskRecord> for TaskOut {
    fn from(t: TaskRecord) -> Self {
        let steps = serde_json::from_str(&t.steps).unwrap_or_default();
        TaskOut {
            id: t.id,
            status: t.status,
            steps,
            total_images: t.total_images,
            completed_images: t.completed_images,
            failed_images: t.failed_images,
            error_message: t.error_message,
            created_at: t.created_at,
            started_at: t.started_at,
            completed_at: t.completed_at,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DuplicateGroup {
    /// Best quality first.
    pub images: Vec<ImageRecord>,
    pub distance: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelStatus {
    pub key: String,
    pub file: String,
    pub label: String,
    pub approx_mb: u32,
    pub downloaded: bool,
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ModelEvent {
    Started {
        key: String,
        label: String,
    },
    Progress {
        key: String,
        downloaded: u64,
        total: Option<u64>,
    },
    Finished {
        key: String,
    },
    Failed {
        key: String,
        error: String,
    },
    AllDone,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProgressEvent {
    TaskStarted {
        task_id: i64,
        total: i64,
    },
    ImageStarted {
        task_id: i64,
        image_id: i64,
    },
    StepStarted {
        task_id: i64,
        image_id: i64,
        step: String,
    },
    StepCompleted {
        task_id: i64,
        image_id: i64,
        step: String,
    },
    Progress {
        task_id: i64,
        image_id: i64,
        completed: i64,
        failed: i64,
        total: i64,
    },
    ImageFailed {
        task_id: i64,
        image_id: i64,
        error: String,
    },
    /// A scan was split into `photos` photos.
    ImageSplit {
        task_id: i64,
        image_id: i64,
        photos: i64,
    },
    /// A photo was in colour, so a batch left it out of colourizing.
    ImageInColour {
        task_id: i64,
        image_id: i64,
    },
    TaskCompleted {
        task_id: i64,
        status: String,
    },
}

/// What deleting stored earlier states freed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Freed {
    pub photos: u64,
    pub bytes: u64,
}
