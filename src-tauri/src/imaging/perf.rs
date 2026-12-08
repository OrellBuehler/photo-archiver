//! A timing, not a test: how long the classic steps of a restore take on a 20 MP
//! scan filed as a JPEG, and how much memory they peak at. 8-bit photos are meant
//! to cost what they cost before 16-bit ones were handled.
//!
//! `cargo test --release --lib imaging::perf -- --ignored --nocapture`

use std::time::{Duration, Instant};

use super::*;

/// A print on white paper, 5472×3648 (20 MP), with grain and a few tilted lines.
fn scan() -> RgbImage {
    let (w, h) = (5472u32, 3648u32);
    let mut img = RgbImage::from_fn(w, h, |x, y| {
        let (mx, my) = (w / 16, h / 16);
        if x < mx || y < my || x >= w - mx || y >= h - my {
            return Rgb([250, 250, 248]);
        }
        let n =
            (x.wrapping_mul(73856093) ^ y.wrapping_mul(19349663)).wrapping_mul(2654435761) >> 28;
        let (fx, fy) = ((x * 255 / w) as i32, (y * 255 / h) as i32);
        Rgb([
            (70 + fx / 2 + n as i32).clamp(0, 255) as u8,
            (60 + fy / 2 + n as i32).clamp(0, 255) as u8,
            (90 + (fx + fy) / 4 + n as i32).clamp(0, 255) as u8,
        ])
    });
    for i in 1..12 {
        let y = h as f32 * i as f32 / 12.0;
        for t in -2..=2 {
            imageproc::drawing::draw_line_segment_mut(
                &mut img,
                (w as f32 / 8.0, y + t as f32),
                (w as f32 * 7.0 / 8.0, y + 40.0 + t as f32),
                Rgb([30, 30, 30]),
            );
        }
    }
    img
}

fn peak_memory_mb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        })
        .unwrap_or(0)
        / 1024
}

#[test]
#[ignore = "a timing: run it with --release"]
fn how_long_a_restore_takes() {
    let dir = std::env::temp_dir().join("pa_perf");
    std::fs::create_dir_all(&dir).unwrap();
    let original = dir.join("original.jpg");
    save_rgb(&scan(), &original).unwrap();
    println!(
        "scan: {} MB JPEG",
        std::fs::metadata(&original).unwrap().len() / 1_000_000
    );

    type Step = fn(&Path) -> Result<()>;
    let steps: [(&str, Step); 5] = [
        ("orient", orient),
        ("crop", crop),
        ("deskew", deskew),
        ("restore_color", restore_color),
        ("remove_dust", remove_dust),
    ];
    let mut best_total = Duration::MAX;
    for pass in 0..3 {
        let path = dir.join("working.jpg");
        std::fs::copy(&original, &path).unwrap();
        let mut total = Duration::ZERO;
        let mut line = format!("pass {pass}:");
        for (name, step) in steps {
            let t = Instant::now();
            step(&path).unwrap();
            let took = t.elapsed();
            total += took;
            line += &format!(" {name} {:.2}s", took.as_secs_f64());
        }
        println!("{line}, total {:.2}s", total.as_secs_f64());
        best_total = best_total.min(total);
    }
    let (w, h) = dimensions(&dir.join("working.jpg")).unwrap();
    println!(
        "RESULT best total {:.2}s, peak memory {} MB, result {w}x{h}",
        best_total.as_secs_f64(),
        peak_memory_mb()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
