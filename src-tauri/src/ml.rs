//! ONNX inference (orientation, line removal, enhancement) via `ort`.
//!
//! NOTE: the model URLs and tensor I/O assumptions below are implemented to the
//! best documented behaviour of these exports but have NOT been validated at
//! runtime in this environment. The first real run is the "validation spike":
//! expect to adjust URLs / normalisation / output scaling per the actual models.
//! Face restoration is wired as SCRFD (detection) → square crop → GFPGAN
//! (restore) → feathered composite; landmark alignment is approximated by a
//! centred square crop, which is good enough for scanned snapshots.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, Result};
use image::{imageops::FilterType, GrayImage, Luma, Rgb, RgbImage};
use ort::execution_providers::{CPUExecutionProvider, ExecutionProviderDispatch};
use ort::inputs;
use ort::session::Session;
use ort::value::Tensor;
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use tauri::ipc::Channel;

use crate::colorize;
use crate::imaging::{open_rgb, save_rgb};
use crate::models::{ModelEvent, ModelStatus};

/// A downloadable ONNX model. `key` is the stable id the UI/API refer to.
pub struct Model {
    pub key: &'static str,
    pub file: &'static str,
    pub url: &'static str,
    pub label: &'static str,
    pub approx_mb: u32,
}

// Community ONNX exports. Treat URLs as defaults that may need updating after
// the first validation run.
pub const RESNET: Model = Model {
    key: "resnet50",
    file: "resnet50.onnx",
    url: "https://github.com/onnx/models/raw/main/validated/vision/classification/resnet/model/resnet50-v1-7.onnx",
    label: "Smart orient (ResNet-50)",
    approx_mb: 98,
};
pub const LAMA: Model = Model {
    key: "lama",
    file: "lama.onnx",
    url: "https://huggingface.co/Carve/LaMa-ONNX/resolve/main/lama_fp32.onnx",
    label: "Scan-line removal (LaMa)",
    approx_mb: 206,
};
pub const ESRGAN: Model = Model {
    key: "realesrgan",
    file: "realesrgan.onnx",
    url: "https://huggingface.co/wide-video/real-esrgan-v1.0.0/resolve/main/real_esrgan_x4.onnx",
    label: "Enhance (Real-ESRGAN ×4)",
    approx_mb: 66,
};
pub const SCRFD: Model = Model {
    key: "scrfd",
    file: "scrfd.onnx",
    url: "https://huggingface.co/RuteNL/SCRFD-face-detection-ONNX/resolve/main/2.5g_bnkps.onnx",
    label: "Face detect (SCRFD)",
    approx_mb: 4,
};
pub const GFPGAN: Model = Model {
    key: "gfpgan",
    file: "gfpgan.onnx",
    url: "https://huggingface.co/facefusion/models-3.0.0/resolve/main/gfpgan_1.4.onnx",
    label: "Face restore (GFPGAN)",
    approx_mb: 333,
};

// DeOldify "artistic" (MIT), converted to ONNX by FaceFusion, who publish it on
// GitHub and on Hugging Face as the same file.
pub const DEOLDIFY: Model = Model {
    key: "deoldify",
    file: "deoldify.onnx",
    url: "https://github.com/facefusion/facefusion-assets/releases/download/models-3.0.0/deoldify_artistic.onnx",
    label: "Colourize (DeOldify)",
    approx_mb: 255,
};

// Face recognition: InsightFace's MobileFaceNet-style ArcFace network from the
// "buffalo_s" pack (`w600k_mbf`), as Immich publishes it, pinned to one revision of
// the repository. InsightFace's code is MIT, but "the pretrained models provided with
// this library are for non-commercial research only" (python-package/README.md, and
// the model card of immich-app/buffalo_s is `license: other`, `license_name:
// insightface`, linking there). The download is checked against `ARCFACE_SHA256`.
pub const ARCFACE: Model = Model {
    key: "arcface",
    file: "arcface.onnx",
    url: "https://huggingface.co/immich-app/buffalo_s/resolve/0ff1751885575e62e084dff70549ce24a11fa5dc/recognition/model.onnx",
    label: "Face recognition (ArcFace)",
    approx_mb: 14,
};

pub(crate) const ARCFACE_SHA256: &str =
    "9cc6e4a75f0e2bf0b1aed94578f144d15175f357bdc05e815e5c4a02b319eb4f";

/// Every model the pipeline can download, in UI display order.
pub const MODELS: &[&Model] = &[
    &RESNET, &LAMA, &SCRFD, &GFPGAN, &DEOLDIFY, &ESRGAN, &ARCFACE,
];

static SESSIONS: OnceLock<Mutex<HashMap<&'static str, Session>>> = OnceLock::new();
// Serialises downloads so two callers never race on the same `.part` file.
static DOWNLOADS: OnceLock<Mutex<()>> = OnceLock::new();

/// Execution providers tried in order; ORT falls back to the next if one fails
/// to load. GPU backends are opt-in build features and always fall back to CPU.
fn execution_providers() -> Vec<ExecutionProviderDispatch> {
    vec![
        #[cfg(feature = "cuda")]
        ort::execution_providers::CUDAExecutionProvider::default().build(),
        #[cfg(feature = "directml")]
        ort::execution_providers::DirectMLExecutionProvider::default().build(),
        CPUExecutionProvider::default().build(),
    ]
}

/// Stream `model` to disk if absent, reporting `(downloaded, total)` as it goes.
/// Writes to a `.part` file and atomically renames only on a complete download.
fn ensure_model<P: FnMut(u64, Option<u64>)>(
    model: &Model,
    model_dir: &Path,
    mut progress: P,
) -> Result<PathBuf> {
    let path = model_dir.join(model.file);
    if path.exists() {
        return Ok(path);
    }
    let _guard = DOWNLOADS.get_or_init(|| Mutex::new(())).lock().unwrap();
    // Another caller may have finished while we waited for the lock.
    if path.exists() {
        return Ok(path);
    }
    std::fs::create_dir_all(model_dir)?;

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(30)))
        .build()
        .into();
    let resp = agent
        .get(model.url)
        .call()
        .map_err(|e| anyhow!("failed to download model {}: {e}", model.file))?;
    let total = resp
        .headers()
        .get("Content-Length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());

    let tmp = path.with_extension("part");
    let mut reader = resp.into_body().into_reader();
    let mut file = std::fs::File::create(&tmp)?;
    let mut buf = [0u8; 64 * 1024];
    let mut downloaded = 0u64;
    let mut sum = Sha256::new();
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(anyhow!("download of {} interrupted: {e}", model.file));
            }
        };
        if let Err(e) = file.write_all(&buf[..n]) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        sum.update(&buf[..n]);
        downloaded += n as u64;
        progress(downloaded, total);
    }
    file.flush()?;
    drop(file);

    // A short read against a known length means a truncated download — don't
    // promote it to the final path, or it would poison every later run.
    if let Some(t) = total {
        if downloaded < t {
            let _ = std::fs::remove_file(&tmp);
            return Err(anyhow!(
                "incomplete download for {} ({downloaded}/{t} bytes)",
                model.file
            ));
        }
    }
    if let Some(want) = expected_sha256(model) {
        let got = hex_lower(&sum.finalize());
        if got != want {
            let _ = std::fs::remove_file(&tmp);
            return Err(anyhow!(
                "the download of {} is not the file expected (checksum {got})",
                model.file
            ));
        }
    }
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Lowercase hex, two digits per byte, the form the pinned checksums are written in.
fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// The SHA-256 a model's file must have, for the models that are pinned to one.
fn expected_sha256(model: &Model) -> Option<&'static str> {
    (model.key == ARCFACE.key).then_some(ARCFACE_SHA256)
}

/// Run `f` with a (lazily created, cached) session for `model`.
fn with_session<F, R>(model: &Model, model_dir: &Path, f: F) -> Result<R>
where
    F: FnOnce(&mut Session) -> Result<R>,
{
    // Download outside the sessions lock so a slow first fetch doesn't block
    // inference on already-loaded models.
    let path = ensure_model(model, model_dir, |_, _| {})?;
    let map = SESSIONS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap();
    if !guard.contains_key(model.key) {
        let session = Session::builder()?
            .with_execution_providers(execution_providers())
            .map_err(|e| anyhow!("{e}"))?
            .commit_from_file(&path)?;
        guard.insert(model.key, session);
    }
    f(guard.get_mut(model.key).unwrap())
}

/// Snapshot of each model's on-disk state for the settings UI.
pub fn statuses(model_dir: &Path) -> Vec<ModelStatus> {
    MODELS
        .iter()
        .map(|m| {
            let path = model_dir.join(m.file);
            let size_bytes = std::fs::metadata(&path).ok().map(|md| md.len());
            ModelStatus {
                key: m.key.to_string(),
                file: m.file.to_string(),
                label: m.label.to_string(),
                approx_mb: m.approx_mb,
                downloaded: path.exists(),
                size_bytes,
            }
        })
        .collect()
}

/// Pre-fetch models (all, or those whose key is in `keys`), streaming progress
/// over `channel`. Already-present models report `Finished` immediately.
pub fn download_models(model_dir: &Path, keys: Option<&[String]>, channel: &Channel<ModelEvent>) {
    for model in MODELS {
        if let Some(keys) = keys {
            if !keys.iter().any(|k| k == model.key) {
                continue;
            }
        }
        if model_dir.join(model.file).exists() {
            let _ = channel.send(ModelEvent::Finished {
                key: model.key.to_string(),
            });
            continue;
        }
        let _ = channel.send(ModelEvent::Started {
            key: model.key.to_string(),
            label: model.label.to_string(),
        });
        let key = model.key.to_string();
        let result = ensure_model(model, model_dir, |downloaded, total| {
            let _ = channel.send(ModelEvent::Progress {
                key: key.clone(),
                downloaded,
                total,
            });
        });
        match result {
            Ok(_) => {
                let _ = channel.send(ModelEvent::Finished {
                    key: model.key.to_string(),
                });
            }
            Err(e) => {
                let _ = channel.send(ModelEvent::Failed {
                    key: model.key.to_string(),
                    error: e.to_string(),
                });
            }
        }
    }
    let _ = channel.send(ModelEvent::AllDone);
}

fn rotate_k(img: &RgbImage, k: usize) -> RgbImage {
    match k % 4 {
        1 => image::imageops::rotate90(img),
        2 => image::imageops::rotate180(img),
        3 => image::imageops::rotate270(img),
        _ => img.clone(),
    }
}

// ─── Auto-orient (ResNet RotNet heuristic) ────────────────────────────────────

const IMAGENET_MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const IMAGENET_STD: [f32; 3] = [0.229, 0.224, 0.225];

fn preprocess_imagenet(img: &RgbImage) -> Vec<f32> {
    let resized = image::imageops::resize(img, 224, 224, FilterType::Triangle);
    let mut data = vec![0f32; 3 * 224 * 224];
    let hw = 224 * 224;
    for (i, p) in resized.pixels().enumerate() {
        for c in 0..3 {
            let v = p[c] as f32 / 255.0;
            data[c * hw + i] = (v - IMAGENET_MEAN[c]) / IMAGENET_STD[c];
        }
    }
    data
}

fn max_softmax(logits: &[f32]) -> f32 {
    let max = logits.iter().cloned().fold(f32::MIN, f32::max);
    let sum: f32 = logits.iter().map(|&l| (l - max).exp()).sum();
    // softmax of the argmax == exp(0) / sum
    1.0 / sum
}

/// Pick the rotation under which a generic classifier is most confident
/// (assumed upright), and bake it in. Operates in place.
pub fn orient(path: &Path, model_dir: &Path) -> Result<bool> {
    let img = open_rgb(path)?;
    let mut best = (0usize, f32::MIN);
    for k in 0..4 {
        let rotated = rotate_k(&img, k);
        let data = preprocess_imagenet(&rotated);
        let conf = with_session(&RESNET, model_dir, |s| {
            let t = Tensor::from_array((vec![1i64, 3, 224, 224], data))?;
            let out = s.run(inputs![t])?;
            let (_, logits) = out[0].try_extract_tensor::<f32>()?;
            Ok(max_softmax(logits))
        })?;
        if conf > best.1 {
            best = (k, conf);
        }
    }
    if best.0 != 0 {
        crate::imaging::turn(path, best.0)?;
    }
    Ok(true)
}

// ─── Scan-line removal (LaMa inpainting) ──────────────────────────────────────

/// Per-row deviation detector (window 5, sensitivity 2.0), dilated vertically.
fn detect_scan_lines(img: &RgbImage) -> GrayImage {
    let gray = image::imageops::grayscale(img);
    let (w, h) = gray.dimensions();
    let half = 2u32; // window 5
    let mut dev = vec![0f32; h as usize];
    if h <= 2 * half {
        return GrayImage::new(w, h);
    }
    let raw = gray.as_raw();
    let row = |y: u32| &raw[(y * w) as usize..((y + 1) * w) as usize];
    dev.par_iter_mut().enumerate().for_each(|(y, d)| {
        let y = y as u32;
        if y < half || y >= h - half {
            return;
        }
        let (cur, above, below) = (row(y), [row(y - 2), row(y - 1)], [row(y + 1), row(y + 2)]);
        let mut acc = 0f64;
        for x in 0..w as usize {
            // Median of the four vertical neighbours = mean of the middle two.
            let mut n = [above[0][x], above[1][x], below[0][x], below[1][x]];
            n.sort_unstable();
            let median = (n[1] as f32 + n[2] as f32) / 2.0;
            acc += (cur[x] as f32 - median).abs() as f64;
        }
        *d = (acc / w as f64) as f32;
    });
    let half = half as i32;
    let inner: Vec<f32> = dev[half as usize..(h as usize - half as usize)].to_vec();
    let n = inner.len().max(1) as f32;
    let mean = inner.iter().sum::<f32>() / n;
    let var = inner.iter().map(|d| (d - mean).powi(2)).sum::<f32>() / n;
    let threshold = mean + 2.0 * var.sqrt();

    let mut mask = GrayImage::new(w, h);
    for y in 0..h {
        if dev[y as usize] > threshold {
            for x in 0..w {
                mask.put_pixel(x, y, Luma([255]));
            }
        }
    }
    imageproc::morphology::dilate(&mask, imageproc::distance_transform::Norm::LInf, 1)
}

/// The LaMa export takes exactly this many pixels a side, so a photo is
/// repaired piece by piece at its own resolution.
const LAMA_SIDE: u32 = 512;
/// Neighbouring pieces overlap, and each one only supplies its middle: the
/// repair is weakest where the piece ends and the surroundings are missing.
const LAMA_MARGIN: u32 = 32;

/// Where the pieces start along a side of `len` pixels (at least `LAMA_SIDE`).
fn lama_starts(len: u32) -> Vec<u32> {
    let step = LAMA_SIDE - 2 * LAMA_MARGIN;
    let mut starts = Vec::new();
    let mut at = 0;
    while at + LAMA_SIDE < len {
        starts.push(at);
        at += step;
    }
    starts.push(len - LAMA_SIDE);
    starts
}

/// The part of a piece starting at `start` that is taken from it: all of it
/// but the margins, which reach to the edge where the photo ends.
fn lama_core(start: u32, len: u32) -> (u32, u32) {
    let from = if start == 0 { 0 } else { start + LAMA_MARGIN };
    let to = if start + LAMA_SIDE >= len {
        len
    } else {
        start + LAMA_SIDE - LAMA_MARGIN
    };
    (from, to)
}

/// One piece through LaMa: `LAMA_SIDE` square, the mask where to repair.
fn lama_tile(tile: &RgbImage, mask: &GrayImage, model_dir: &Path) -> Result<RgbImage> {
    let side = LAMA_SIDE as i64;
    let hw = (LAMA_SIDE * LAMA_SIDE) as usize;
    let mut img_data = vec![0f32; 3 * hw];
    for (i, p) in tile.pixels().enumerate() {
        for c in 0..3 {
            img_data[c * hw + i] = p[c] as f32 / 255.0;
        }
    }
    let mask_data: Vec<f32> = mask
        .pixels()
        .map(|p| if p[0] > 127 { 1.0 } else { 0.0 })
        .collect();

    let out = with_session(&LAMA, model_dir, |s| {
        let image_t = Tensor::from_array((vec![1i64, 3, side, side], img_data))?;
        let mask_t = Tensor::from_array((vec![1i64, 1, side, side], mask_data))?;
        let outputs = s.run(inputs![image_t, mask_t])?;
        let (_, data) = outputs[0].try_extract_tensor::<f32>()?;
        Ok(data.to_vec())
    })?;
    if out.len() != 3 * hw {
        return Err(anyhow!("the scan-line model returned {} values", out.len()));
    }

    // Exports differ in whether they answer in 0..1 or 0..255. The pixels
    // outside the mask come back as they went in, so they tell which.
    let (mut sum_in, mut sum_out) = (0f64, 0f64);
    for (i, (p, m)) in tile.pixels().zip(mask.pixels()).enumerate() {
        if m[0] <= 127 {
            sum_in += p[0] as f64;
            sum_out += out[i] as f64;
        }
    }
    let scale = if sum_out * 16.0 < sum_in { 255.0 } else { 1.0 };

    let mut result = RgbImage::new(LAMA_SIDE, LAMA_SIDE);
    for (i, p) in result.pixels_mut().enumerate() {
        let r = (out[i] * scale).clamp(0.0, 255.0) as u8;
        let g = (out[hw + i] * scale).clamp(0.0, 255.0) as u8;
        let b = (out[2 * hw + i] * scale).clamp(0.0, 255.0) as u8;
        *p = Rgb([r, g, b]);
    }
    Ok(result)
}

pub fn remove_lines(path: &Path, model_dir: &Path) -> Result<bool> {
    let img = open_rgb(path)?;
    let (w, h) = img.dimensions();
    let mask = detect_scan_lines(&img);
    if mask.pixels().all(|p| p[0] == 0) {
        return Ok(true);
    }

    // A photo smaller than one piece is widened by repeating its edge.
    let (pw, ph) = (w.max(LAMA_SIDE), h.max(LAMA_SIDE));
    let padded = RgbImage::from_fn(pw, ph, |x, y| *img.get_pixel(x.min(w - 1), y.min(h - 1)));
    let padded_mask = GrayImage::from_fn(pw, ph, |x, y| {
        if x < w && y < h {
            *mask.get_pixel(x, y)
        } else {
            Luma([0])
        }
    });

    let mut composed = img.clone();
    for &ty in &lama_starts(ph) {
        let (y0, y1) = lama_core(ty, ph);
        for &tx in &lama_starts(pw) {
            let (x0, x1) = lama_core(tx, pw);
            let wanted =
                (y0..y1.min(h)).any(|y| (x0..x1.min(w)).any(|x| mask.get_pixel(x, y)[0] > 127));
            if !wanted {
                continue;
            }
            let tile = image::imageops::crop_imm(&padded, tx, ty, LAMA_SIDE, LAMA_SIDE).to_image();
            let tile_mask =
                image::imageops::crop_imm(&padded_mask, tx, ty, LAMA_SIDE, LAMA_SIDE).to_image();
            let repaired = lama_tile(&tile, &tile_mask, model_dir)?;
            // Take the repaired pixels only where the mask was set.
            for y in y0..y1.min(h) {
                for x in x0..x1.min(w) {
                    if mask.get_pixel(x, y)[0] > 127 {
                        composed.put_pixel(x, y, *repaired.get_pixel(x - tx, y - ty));
                    }
                }
            }
        }
    }
    save_rgb(&composed, path)?;
    Ok(true)
}

// ─── Enhancement (Real-ESRGAN x4 upscale) ─────────────────────────────────────

/// Upscale `src` into `dest` via Real-ESRGAN. Face restoration is a follow-up
/// (needs a face-detection + alignment stage).
pub fn enhance(src: &Path, dest: &Path, model_dir: &Path) -> Result<()> {
    let mut img = open_rgb(src)?;
    // Cap input size like the original pipeline to bound memory.
    let (w, h) = img.dimensions();
    let max_dim = 1024u32;
    if w.max(h) > max_dim {
        let scale = max_dim as f32 / w.max(h) as f32;
        img = image::imageops::resize(
            &img,
            (w as f32 * scale) as u32,
            (h as f32 * scale) as u32,
            FilterType::Triangle,
        );
    }
    let (iw, ih) = img.dimensions();
    let hw = (iw * ih) as usize;
    let mut data = vec![0f32; 3 * hw];
    for (i, p) in img.pixels().enumerate() {
        for c in 0..3 {
            data[c * hw + i] = p[c] as f32 / 255.0;
        }
    }

    let (out, ow, oh) = with_session(&ESRGAN, model_dir, |s| {
        let t = Tensor::from_array((vec![1i64, 3, ih as i64, iw as i64], data))?;
        let outputs = s.run(inputs![t])?;
        let (shape, vals) = outputs[0].try_extract_tensor::<f32>()?;
        // shape = [1,3,OH,OW]
        let oh = shape[2] as u32;
        let ow = shape[3] as u32;
        Ok((vals.to_vec(), ow, oh))
    })?;

    let ohw = (ow * oh) as usize;
    let scale = if out.iter().cloned().fold(0f32, f32::max) <= 1.5 {
        255.0
    } else {
        1.0
    };
    let mut result = RgbImage::new(ow, oh);
    for (i, p) in result.pixels_mut().enumerate() {
        let r = (out[i] * scale).clamp(0.0, 255.0) as u8;
        let g = (out[ohw + i] * scale).clamp(0.0, 255.0) as u8;
        let b = (out[2 * ohw + i] * scale).clamp(0.0, 255.0) as u8;
        *p = Rgb([r, g, b]);
    }

    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    save_rgb(&result, dest)?;
    Ok(())
}

// ─── Face restoration (SCRFD detect → GFPGAN restore) ──────────────────────────

/// A detected face box in original-image pixel coordinates, with the five
/// landmarks (eyes, nose, mouth corners) when the model exports them.
struct Face {
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    score: f32,
    kps: Option<[[f32; 2]; 5]>,
}

fn iou(a: &Face, b: &Face) -> f32 {
    let xx1 = a.x1.max(b.x1);
    let yy1 = a.y1.max(b.y1);
    let xx2 = a.x2.min(b.x2);
    let yy2 = a.y2.min(b.y2);
    let inter = (xx2 - xx1).max(0.0) * (yy2 - yy1).max(0.0);
    let area_a = (a.x2 - a.x1).max(0.0) * (a.y2 - a.y1).max(0.0);
    let area_b = (b.x2 - b.x1).max(0.0) * (b.y2 - b.y1).max(0.0);
    let union = area_a + area_b - inter;
    if union <= 0.0 {
        0.0
    } else {
        inter / union
    }
}

fn nms(mut faces: Vec<Face>, iou_thresh: f32) -> Vec<Face> {
    faces.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut keep: Vec<Face> = Vec::new();
    'outer: for f in faces {
        for k in &keep {
            if iou(&f, k) > iou_thresh {
                continue 'outer;
            }
        }
        keep.push(f);
    }
    keep
}

/// Detect faces with SCRFD. Letterboxes the image into 640×640 (top-left
/// aligned), decodes the per-stride score/bbox heads, runs NMS, and maps boxes
/// back to original coordinates. Works with both the keypoint (9-output) and
/// plain (6-output) SCRFD exports; only the first has landmarks.
fn detect_faces(img: &RgbImage, model_dir: &Path) -> Result<Vec<Face>> {
    detect_faces_above(img, model_dir, 0.5)
}

fn detect_faces_above(img: &RgbImage, model_dir: &Path, score_thresh: f32) -> Result<Vec<Face>> {
    const INPUT: u32 = 640;
    const STRIDES: [usize; 3] = [8, 16, 32];
    const NUM_ANCHORS: usize = 2;

    let (w, h) = img.dimensions();
    let scale = INPUT as f32 / w.max(h).max(1) as f32;
    let nw = ((w as f32 * scale).round() as u32).clamp(1, INPUT);
    let nh = ((h as f32 * scale).round() as u32).clamp(1, INPUT);
    let resized = image::imageops::resize(img, nw, nh, FilterType::Triangle);
    let mut canvas = RgbImage::from_pixel(INPUT, INPUT, Rgb([0, 0, 0]));
    image::imageops::overlay(&mut canvas, &resized, 0, 0);

    let hw = (INPUT * INPUT) as usize;
    let mut data = vec![0f32; 3 * hw];
    for (i, p) in canvas.pixels().enumerate() {
        for c in 0..3 {
            data[c * hw + i] = (p[c] as f32 - 127.5) / 128.0;
        }
    }

    let mut faces = with_session(&SCRFD, model_dir, |s| {
        let t = Tensor::from_array((vec![1i64, 3, INPUT as i64, INPUT as i64], data))?;
        let out = s.run(inputs![t])?;
        let mut faces: Vec<Face> = Vec::new();
        for (si, &stride) in STRIDES.iter().enumerate() {
            let (_, scores) = out[si].try_extract_tensor::<f32>()?;
            let (_, bboxes) = out[STRIDES.len() + si].try_extract_tensor::<f32>()?;
            let kps = if out.len() >= 3 * STRIDES.len() {
                Some(out[2 * STRIDES.len() + si].try_extract_tensor::<f32>()?.1)
            } else {
                None
            };
            let grid = INPUT as usize / stride;
            for i in 0..scores.len() {
                let sc = scores[i];
                if sc < score_thresh {
                    continue;
                }
                let cell = i / NUM_ANCHORS;
                let cx = (cell % grid) as f32 * stride as f32;
                let cy = (cell / grid) as f32 * stride as f32;
                let l = bboxes[i * 4] * stride as f32;
                let t = bboxes[i * 4 + 1] * stride as f32;
                let r = bboxes[i * 4 + 2] * stride as f32;
                let b = bboxes[i * 4 + 3] * stride as f32;
                let kps = kps.map(|k| {
                    let mut points = [[0f32; 2]; 5];
                    for (j, p) in points.iter_mut().enumerate() {
                        *p = [
                            cx + k[i * 10 + 2 * j] * stride as f32,
                            cy + k[i * 10 + 2 * j + 1] * stride as f32,
                        ];
                    }
                    points
                });
                faces.push(Face {
                    x1: cx - l,
                    y1: cy - t,
                    x2: cx + r,
                    y2: cy + b,
                    score: sc,
                    kps,
                });
            }
        }
        Ok(faces)
    })?;

    faces = nms(faces, 0.4);
    let inv = 1.0 / scale;
    for f in &mut faces {
        f.x1 *= inv;
        f.y1 *= inv;
        f.x2 *= inv;
        f.y2 *= inv;
        for p in f.kps.iter_mut().flatten() {
            p[0] *= inv;
            p[1] *= inv;
        }
    }
    Ok(faces)
}

/// Restore a 512×512 RGB face crop with GFPGAN. Input/output are normalised to
/// [-1, 1] (RGB, NCHW), per the canonical ONNX export.
fn gfpgan_restore(face: &RgbImage, model_dir: &Path) -> Result<RgbImage> {
    let hw = 512 * 512usize;
    let mut data = vec![0f32; 3 * hw];
    for (i, p) in face.pixels().enumerate() {
        for c in 0..3 {
            data[c * hw + i] = (p[c] as f32 / 255.0 - 0.5) / 0.5;
        }
    }
    let out = with_session(&GFPGAN, model_dir, |s| {
        let t = Tensor::from_array((vec![1i64, 3, 512, 512], data))?;
        let outputs = s.run(inputs![t])?;
        let (_, vals) = outputs[0].try_extract_tensor::<f32>()?;
        Ok(vals.to_vec())
    })?;
    let denorm = |v: f32| (((v.clamp(-1.0, 1.0) + 1.0) / 2.0) * 255.0).round() as u8;
    let mut img = RgbImage::new(512, 512);
    for (i, p) in img.pixels_mut().enumerate() {
        *p = Rgb([denorm(out[i]), denorm(out[hw + i]), denorm(out[2 * hw + i])]);
    }
    Ok(img)
}

/// Composite `patch` (size×size) into `dst` at `(ox, oy)`, feathering the edges
/// so restored faces blend into the original photo without a hard seam.
fn blend_in(dst: &mut RgbImage, patch: &RgbImage, ox: u32, oy: u32, size: u32) {
    let feather = (size as f32 * 0.12).max(1.0);
    for j in 0..size {
        for i in 0..size {
            let edge = i.min(size - 1 - i).min(j).min(size - 1 - j) as f32;
            let wgt = (edge / feather).clamp(0.0, 1.0);
            let o = *dst.get_pixel(ox + i, oy + j);
            let q = *patch.get_pixel(i, j);
            let mix = |a: u8, b: u8| (a as f32 * (1.0 - wgt) + b as f32 * wgt).round() as u8;
            dst.put_pixel(
                ox + i,
                oy + j,
                Rgb([mix(o[0], q[0]), mix(o[1], q[1]), mix(o[2], q[2])]),
            );
        }
    }
}

/// Detect faces and restore each one in place. A no-op (Ok) when no faces are
/// found, so it is safe to include in any preset.
pub fn restore_faces(path: &Path, model_dir: &Path) -> Result<bool> {
    let mut img = open_rgb(path)?;
    let (w, h) = img.dimensions();
    // Too small to crop a meaningful face from — nothing to do.
    if w < 16 || h < 16 {
        return Ok(true);
    }
    let faces = detect_faces(&img, model_dir)?;
    if faces.is_empty() {
        return Ok(true);
    }
    let max_side = w.min(h) as i32;
    for f in faces {
        let cx = (f.x1 + f.x2) / 2.0;
        let cy = (f.y1 + f.y2) / 2.0;
        // Square crop around the face with a 40% margin for context.
        let side = ((f.x2 - f.x1).max(f.y2 - f.y1) * 1.4).round() as i32;
        let size = side.clamp(16, max_side);
        if size < 16 {
            continue;
        }
        let sx = ((cx - size as f32 / 2.0).round() as i32).clamp(0, w as i32 - size) as u32;
        let sy = ((cy - size as f32 / 2.0).round() as i32).clamp(0, h as i32 - size) as u32;
        let size = size as u32;

        let crop = image::imageops::crop_imm(&img, sx, sy, size, size).to_image();
        let face512 = image::imageops::resize(&crop, 512, 512, FilterType::Triangle);
        let restored512 = match gfpgan_restore(&face512, model_dir) {
            Ok(r) => r,
            Err(e) => {
                log::warn!("gfpgan restore failed: {e}");
                continue;
            }
        };
        let restored = image::imageops::resize(&restored512, size, size, FilterType::Triangle);
        blend_in(&mut img, &restored, sx, sy, size);
    }
    save_rgb(&img, path)?;
    Ok(true)
}

// ─── Colourization (DeOldify) ──────────────────────────────────────────────────

/// Long side of the copy DeOldify is given. It was trained on small pictures and
/// colours them best near this size; the colours are spread over the full size.
const COLORIZE_SIDE: u32 = 512;

/// Paint a black-and-white photo in place. The network sees a small grey copy; its
/// colours are laid over the photo's own lightness, so nothing of the scan's
/// detail is lost. With `only_bw`, a photo that is in colour already is left
/// alone and `false` is returned.
pub fn colorize(path: &Path, model_dir: &Path, only_bw: bool) -> Result<bool> {
    let img = open_rgb(path)?;
    if only_bw && !colorize::is_black_and_white(&img) {
        return Ok(false);
    }
    let (mw, mh) = colorize::model_size(img.width(), img.height(), COLORIZE_SIDE);
    let input = colorize::model_input(&img, mw, mh);
    let painted = with_session(&DEOLDIFY, model_dir, |s| {
        let t = Tensor::from_array((vec![1i64, 3, mh as i64, mw as i64], input))?;
        let outputs = s.run(inputs![t])?;
        let (shape, vals) = outputs[0].try_extract_tensor::<f32>()?;
        if shape.len() != 4 || shape[1] != 3 || shape[2] != mh as i64 || shape[3] != mw as i64 {
            return Err(anyhow!(
                "the colourizer returned an unexpected shape {shape:?}"
            ));
        }
        Ok(vals.to_vec())
    })?;
    let (a, b) = colorize::chroma_of(&painted, mw, mh);
    save_rgb(&colorize::merge(&img, &a, &b, mw, mh), path)?;
    Ok(true)
}

// ─── Face recognition (SCRFD landmarks → aligned crop → ArcFace) ───────────────

/// A face found for recognition, in pixels of the picture it was found on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FoundFace {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    pub score: f32,
    /// Left eye, right eye, nose, left and right corner of the mouth, as the
    /// face sees them (the left eye is on the image's left).
    pub landmarks: [[f32; 2]; 5],
}

/// The side of a tile, in picture pixels, that a large picture is searched in
/// besides being searched whole. The detector looks at 640 pixels at a time, so
/// the faces of a group on a big scan would be too small for it otherwise.
const FACE_TILE: u32 = 1280;

/// Where tiles of `side` start along a length of `len` so that they cover all of
/// it and overlap by at least a quarter.
fn tile_starts(len: u32, side: u32) -> Vec<u32> {
    if len <= side {
        return vec![0];
    }
    let n = (len - side).div_ceil(side * 3 / 4) + 1;
    (0..n)
        .map(|i| ((len - side) as u64 * i as u64 / (n - 1) as u64) as u32)
        .collect()
}

/// The faces of a picture, best first. Only faces the detector gave landmarks for
/// are kept: without them a face cannot be lined up for recognition. A big picture
/// is searched whole and then tile by tile; a face cut by the edge of a tile is
/// left to the tile that sees it entirely.
pub fn find_faces(img: &RgbImage, model_dir: &Path) -> Result<Vec<FoundFace>> {
    let (w, h) = img.dimensions();
    if w < 16 || h < 16 {
        return Ok(Vec::new());
    }
    let mut faces = detect_faces_above(img, model_dir, FACE_MIN_SCORE)?;
    if w.max(h) >= FACE_TILE * 5 / 4 {
        let margin = (FACE_TILE / 32) as f32;
        for y0 in tile_starts(h, FACE_TILE) {
            for x0 in tile_starts(w, FACE_TILE) {
                let (tw, th) = ((w - x0).min(FACE_TILE), (h - y0).min(FACE_TILE));
                let tile = image::imageops::crop_imm(img, x0, y0, tw, th).to_image();
                for mut f in detect_faces_above(&tile, model_dir, FACE_MIN_SCORE)? {
                    let cut = (x0 > 0 && f.x1 < margin)
                        || (y0 > 0 && f.y1 < margin)
                        || (x0 + tw < w && f.x2 > tw as f32 - margin)
                        || (y0 + th < h && f.y2 > th as f32 - margin);
                    if cut {
                        continue;
                    }
                    let (dx, dy) = (x0 as f32, y0 as f32);
                    f.x1 += dx;
                    f.x2 += dx;
                    f.y1 += dy;
                    f.y2 += dy;
                    for p in f.kps.iter_mut().flatten() {
                        p[0] += dx;
                        p[1] += dy;
                    }
                    faces.push(f);
                }
            }
        }
        faces = nms(faces, 0.4);
    }
    let mut found: Vec<FoundFace> = faces
        .into_iter()
        .filter_map(|f| {
            Some(FoundFace {
                x1: f.x1,
                y1: f.y1,
                x2: f.x2,
                y2: f.y2,
                score: f.score,
                landmarks: f.kps?,
            })
        })
        .collect();
    found.sort_by(|a, b| b.score.total_cmp(&a.score));
    Ok(found)
}

/// How sure the detector must be for a face to be kept at all.
pub const FACE_MIN_SCORE: f32 = 0.5;

/// The side of the aligned face crop ArcFace is given.
pub const FACE_SIZE: u32 = 112;

/// What the network says about an aligned face crop (`FACE_SIZE` square): a list
/// of numbers, scaled to length 1, that lie close together for one person.
pub fn embed_face(face: &RgbImage, model_dir: &Path) -> Result<Vec<f32>> {
    if face.dimensions() != (FACE_SIZE, FACE_SIZE) {
        return Err(anyhow!(
            "a face crop must be {FACE_SIZE}×{FACE_SIZE} pixels"
        ));
    }
    let hw = (FACE_SIZE * FACE_SIZE) as usize;
    let mut data = vec![0f32; 3 * hw];
    for (i, p) in face.pixels().enumerate() {
        for c in 0..3 {
            data[c * hw + i] = (p[c] as f32 - 127.5) / 127.5;
        }
    }
    let mut out = with_session(&ARCFACE, model_dir, |s| {
        let t = Tensor::from_array((vec![1i64, 3, FACE_SIZE as i64, FACE_SIZE as i64], data))?;
        let outputs = s.run(inputs![t])?;
        let (_, vals) = outputs[0].try_extract_tensor::<f32>()?;
        Ok(vals.to_vec())
    })?;
    let norm = out.iter().map(|v| v * v).sum::<f32>().sqrt();
    if !(norm.is_finite() && norm > 0.0) {
        return Err(anyhow!("the recognition model returned no usable result"));
    }
    out.iter_mut().for_each(|v| *v /= norm);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imaging::{rgb_to_lab, srgb_lut};

    #[test]
    fn scan_line_pieces_cover_every_pixel_once_their_margins_are_dropped() {
        for len in [512, 513, 600, 960, 961, 1904, 1912, 2864, 4128, 9999] {
            let starts = lama_starts(len);
            let mut next = 0;
            for &s in &starts {
                assert!(s + LAMA_SIDE <= len, "{len}: piece at {s} leaves the photo");
                let (from, to) = lama_core(s, len);
                assert!(from <= next, "{len}: gap before {from}");
                assert!(from >= s && to <= s + LAMA_SIDE);
                next = next.max(to);
            }
            assert_eq!(next, len, "{len}");
        }
    }

    #[test]
    fn sha256_of_known_input_is_its_lowercase_hex() {
        assert_eq!(
            hex_lower(&Sha256::digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_lower(&Sha256::digest(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn hex_is_zero_padded_per_byte() {
        assert_eq!(hex_lower(&[0x00, 0x01, 0x0a, 0xff]), "00010aff");
    }

    #[test]
    fn pinned_checksum_is_written_the_way_the_download_check_prints_it() {
        assert_eq!(ARCFACE_SHA256.len(), 64);
        assert!(ARCFACE_SHA256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    }

    /// Runs the real model, see `model_dir`.
    #[test]
    #[ignore]
    fn scan_lines_are_repaired_on_photos_of_any_size() {
        let model_dir = model_dir();
        let dir = std::env::temp_dir().join(format!("pa_lines_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (w, h) in [(1912u32, 1904u32), (700, 300), (1100, 513)] {
            let clean = RgbImage::from_fn(w, h, |x, y| {
                let v =
                    (60.0 + 120.0 * (x as f32 / w as f32) + 30.0 * (y as f32 / 40.0).sin()) as u8;
                Rgb([v, v.saturating_sub(10), v.saturating_sub(25)])
            });
            let mut scan = clean.clone();
            let line = h / 2 + 7;
            for x in 0..w {
                scan.put_pixel(x, line, Rgb([255, 255, 255]));
            }
            assert!(detect_scan_lines(&scan).pixels().any(|p| p[0] > 0));
            let path = dir.join(format!("{w}x{h}.png"));
            scan.save(&path).unwrap();
            assert!(remove_lines(&path, &model_dir).unwrap());
            let out = image::open(&path).unwrap().to_rgb8();
            assert_eq!(out.dimensions(), (w, h));
            let mut worst = 0i32;
            for x in 0..w {
                for c in 0..3 {
                    let d = out.get_pixel(x, line)[c] as i32 - clean.get_pixel(x, line)[c] as i32;
                    worst = worst.max(d.abs());
                }
            }
            assert!(worst < 40, "{w}x{h}: the line is still {worst} off");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tiles_cover_a_long_side_with_a_quarter_overlap() {
        assert_eq!(tile_starts(900, 1280), vec![0]);
        assert_eq!(tile_starts(1280, 1280), vec![0]);
        assert_eq!(tile_starts(3200, 1280), vec![0, 960, 1920]);
        for len in [1281, 1600, 2000, 3001, 6000, 9999] {
            let starts = tile_starts(len, 1280);
            assert_eq!(starts[0], 0);
            assert_eq!(starts[starts.len() - 1] + 1280, len, "{len}");
            for pair in starts.windows(2) {
                assert!(pair[1] - pair[0] <= 960, "{len}: {starts:?}");
            }
        }
    }

    /// The tests that run a real model are ignored, so that CI does not download
    /// it. To run them: `PHOTO_ARCHIVER_MODEL_DIR=<a folder that holds
    /// the models> cargo test -- --ignored`; the folder may be empty, then the
    /// models are downloaded into it.
    fn model_dir() -> PathBuf {
        std::env::var_os("PHOTO_ARCHIVER_MODEL_DIR")
            .map(PathBuf::from)
            .expect("set PHOTO_ARCHIVER_MODEL_DIR to the folder with the models")
    }

    fn lab_of(img: &RgbImage) -> Vec<(f32, f32, f32)> {
        let lin = srgb_lut();
        img.pixels()
            .map(|p| rgb_to_lab(lin, p[0], p[1], p[2]))
            .collect()
    }

    /// The mean and the largest change of lightness between two pictures, and the
    /// mean chroma of the second.
    fn compare(before: &RgbImage, after: &RgbImage) -> (f32, f32, f32) {
        assert_eq!(before.dimensions(), after.dimensions());
        let (x, y) = (lab_of(before), lab_of(after));
        let moved: Vec<f32> = x.iter().zip(&y).map(|(p, q)| (p.0 - q.0).abs()).collect();
        let n = moved.len() as f32;
        (
            moved.iter().sum::<f32>() / n,
            moved.iter().cloned().fold(0.0, f32::max),
            y.iter().map(|p| p.1.hypot(p.2)).sum::<f32>() / n,
        )
    }

    fn sample() -> RgbImage {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/assets/after-3.webp");
        open_rgb(&path).unwrap()
    }

    #[test]
    #[ignore = "runs the real DeOldify model (255 MB), see model_dir"]
    fn the_real_model_colours_a_photo_and_keeps_every_bit_of_its_lightness() {
        let dir = std::env::temp_dir().join(format!("pa_colorize_real_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let models = model_dir();

        // A public-domain print (Library of Congress), as plain grey and at 2000 px.
        let grey = image::DynamicImage::ImageRgb8(sample())
            .grayscale()
            .into_rgb8();
        let (w, h) = grey.dimensions();
        let big = image::imageops::resize(&grey, 2000, 2000 * h / w, FilterType::Lanczos3);
        for (name, photo) in [("small", grey.clone()), ("big", big)] {
            let path = dir.join(format!("{name}.png"));
            save_rgb(&photo, &path).unwrap();
            let started = std::time::Instant::now();
            assert!(colorize(&path, &models, true).unwrap());
            println!("{name} {:?}: {:?}", photo.dimensions(), started.elapsed());

            let done = open_rgb(&path).unwrap();
            let (mean, worst, chroma) = compare(&photo, &done);
            println!("{name}: lightness moved {mean:.3} on average, {worst:.2} at most; chroma {chroma:.1}");
            assert!(
                mean < 0.2 && worst < 1.0,
                "lightness moved {mean} / {worst}"
            );
            assert!(chroma > 5.0, "mean chroma {chroma}");
        }

        // Skin is warm. Red and blue swapped, or a/b in the wrong order, is not.
        let done = open_rgb(&dir.join("small.png")).unwrap();
        let (mut a, mut b, mut n) = (0.0, 0.0, 0.0);
        for y in 190..300 {
            for x in 360..500 {
                let p = done.get_pixel(x, y);
                let (_, pa, pb) = rgb_to_lab(srgb_lut(), p[0], p[1], p[2]);
                (a, b, n) = (a + pa, b + pb, n + 1.0);
            }
        }
        println!("face: a {:.1} b {:.1}", a / n, b / n);
        assert!(
            a / n > 3.0 && b / n > 3.0,
            "the face is not warm: a {} b {}",
            a / n,
            b / n
        );

        // A photo in colour is left alone in a batch, and painted when asked for.
        let colour = dir.join("colour.png");
        save_rgb(&sample_in_colour(), &colour).unwrap();
        let bytes = std::fs::read(&colour).unwrap();
        assert!(!colorize(&colour, &models, true).unwrap());
        assert_eq!(std::fs::read(&colour).unwrap(), bytes);
        assert!(colorize(&colour, &models, false).unwrap());
        assert_ne!(std::fs::read(&colour).unwrap(), bytes);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn sample_in_colour() -> RgbImage {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/assets/after-2.webp");
        open_rgb(&path).unwrap()
    }
}
