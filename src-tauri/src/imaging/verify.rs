//! Telling a damaged photo file from a sound one.
//!
//! Opening a photo is not enough for that: the decoder the app opens a JPEG with
//! fills in what is missing with grey and says nothing. PNG and TIFF files carry
//! checksums of their pixels, so any change to those is noticed here. A JPEG has
//! none, but its codes have to come to exactly as many blocks as the picture has.
//! After a cut or a hole they do not; a single wrong bit can go unnoticed, and so can
//! a hole in a progressive JPEG, which this app never writes. Damage to the metadata
//! alone is not looked for.

use std::io::Cursor;
use std::path::Path;

use anyhow::{ensure, Context, Result};
use image::ImageFormat;
use tiff::tags::{CompressionMethod, Tag};
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::options::DecoderOptions;

use super::open_image;

const CUT_SHORT: &str = "The end of the file is missing";
const MISCOUNT: &str = "Part of the picture data is damaged";

/// Read a photo file in full, by what it holds rather than by its name, and say what
/// is wrong with it. A decoder may also panic on a damaged file.
pub(crate) fn verify(path: &Path) -> Result<()> {
    let bytes = std::fs::read(path)?;
    ensure!(!bytes.is_empty(), "The file is empty");
    match image::guess_format(&bytes) {
        Ok(ImageFormat::Jpeg) => verify_jpeg(&bytes),
        Ok(ImageFormat::Png) => verify_png(&bytes),
        Ok(ImageFormat::Tiff) if verify_tiff(&bytes)? => Ok(()),
        _ => open_image(path).map(drop),
    }
}

fn verify_jpeg(jpeg: &[u8]) -> Result<()> {
    if count_blocks(jpeg)? {
        return Ok(());
    }
    let options = DecoderOptions::default()
        .set_strict_mode(true)
        .set_max_width(usize::MAX)
        .set_max_height(usize::MAX);
    zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(jpeg), options).decode()?;
    // Pixel data never looks like a marker, so in a whole file the end marker comes
    // after the last start of a scan, also when there is a thumbnail in front.
    let last = |marker: u8| jpeg.windows(2).rposition(|w| w == [0xFF, marker]);
    ensure!(last(0xD9) > last(0xDA), CUT_SHORT);
    Ok(())
}

/// The codes of a Huffman table by the next 16 bits of the data: how many of them
/// are the code (0 for none), and what it stands for.
type Codes = Vec<(u8, u8)>;

struct Component {
    id: u8,
    across: usize,
    down: usize,
    scanned: bool,
}

/// Go through the codes of a baseline JPEG, which is what this app and scanners
/// write, and check that they come to the blocks the picture has. Returns false for
/// a JPEG of another kind, which has to be decoded instead.
fn count_blocks(jpeg: &[u8]) -> Result<bool> {
    let mut tables: [[Codes; 4]; 2] = Default::default();
    let mut components: Vec<Component> = Vec::new();
    let (mut width, mut height, mut interval) = (0, 0, 0);
    let mut at = 2;
    loop {
        let marker = next_marker(jpeg, &mut at)?;
        if marker == 0xD9 {
            ensure!(
                !components.is_empty() && components.iter().all(|c| c.scanned),
                MISCOUNT
            );
            return Ok(true);
        }
        let len = jpeg.get(at..at + 2).context(CUT_SHORT)?;
        let len = u16::from_be_bytes([len[0], len[1]]) as usize;
        let data = jpeg.get(at + 2..at + len).context(CUT_SHORT)?;
        at += len;
        match marker {
            0xC4 => read_tables(data, &mut tables)?,
            0xC0 | 0xC1 => {
                ensure!(data.len() >= 6, MISCOUNT);
                height = u16::from_be_bytes([data[1], data[2]]) as usize;
                width = u16::from_be_bytes([data[3], data[4]]) as usize;
                components = data[6..]
                    .chunks_exact(3)
                    .map(|c| Component {
                        id: c[0],
                        across: (c[1] >> 4) as usize,
                        down: (c[1] & 15) as usize,
                        scanned: false,
                    })
                    .collect();
                ensure!(
                    components.iter().all(|c| c.across > 0 && c.down > 0),
                    MISCOUNT
                );
            }
            // Progressive, lossless or arithmetic.
            0xC2..=0xCF => return Ok(false),
            0xDD => {
                ensure!(data.len() >= 2, MISCOUNT);
                interval = u16::from_be_bytes([data[0], data[1]]) as usize;
            }
            0xDA => {
                let widest = components
                    .iter()
                    .map(|c| c.across)
                    .max()
                    .context(MISCOUNT)?;
                let tallest = components.iter().map(|c| c.down).max().context(MISCOUNT)?;
                let count = *data.first().context(MISCOUNT)? as usize;
                // The blocks of one unit of the scan, each by its two tables.
                let mut unit = Vec::new();
                let (mut units_across, mut units_down) =
                    (width.div_ceil(8 * widest), height.div_ceil(8 * tallest));
                for spec in data[1..].chunks_exact(2).take(count) {
                    let component = components
                        .iter_mut()
                        .find(|c| c.id == spec[0])
                        .context(MISCOUNT)?;
                    component.scanned = true;
                    let blocks = if count == 1 {
                        units_across = (width * component.across).div_ceil(8 * widest);
                        units_down = (height * component.down).div_ceil(8 * tallest);
                        1
                    } else {
                        component.across * component.down
                    };
                    let dc = tables[0].get((spec[1] >> 4) as usize).context(MISCOUNT)?;
                    let ac = tables[1].get((spec[1] & 15) as usize).context(MISCOUNT)?;
                    ensure!(!dc.is_empty() && !ac.is_empty(), MISCOUNT);
                    unit.resize(unit.len() + blocks, (dc, ac));
                }
                let mut bits = Bits::new(&jpeg[at..]);
                for n in 0..units_across * units_down {
                    if interval > 0 && n > 0 && n % interval == 0 {
                        bits.finish()?;
                        let restart = 0xD0 + ((n / interval - 1) % 8) as u8;
                        ensure!(next_marker(bits.data, &mut bits.at)? == restart, MISCOUNT);
                    }
                    for (dc, ac) in &unit {
                        bits.pass_block(dc, ac)?;
                    }
                }
                bits.finish()?;
                at += bits.at;
            }
            _ => {}
        }
    }
}

/// The marker at `at`, which is moved past it. Any number of FF may come before it.
fn next_marker(jpeg: &[u8], at: &mut usize) -> Result<u8> {
    ensure!(*jpeg.get(*at).context(CUT_SHORT)? == 0xFF, MISCOUNT);
    while *jpeg.get(*at).context(CUT_SHORT)? == 0xFF {
        *at += 1;
    }
    *at += 1;
    Ok(jpeg[*at - 1])
}

fn read_tables(mut data: &[u8], tables: &mut [[Codes; 4]; 2]) -> Result<()> {
    while let Some((&which, rest)) = data.split_first() {
        let (counts, rest) = rest.split_first_chunk::<16>().context(MISCOUNT)?;
        let mut values = rest.iter();
        let mut codes = Vec::with_capacity(1 << 16);
        for (len, &count) in (1..=16).zip(counts) {
            for _ in 0..count {
                let value = *values.next().context(MISCOUNT)?;
                codes.resize(codes.len() + (1 << (16 - len)), (len, value));
            }
        }
        ensure!(codes.len() <= 1 << 16, MISCOUNT);
        codes.resize(1 << 16, (0, 0));
        *tables
            .get_mut((which >> 4) as usize)
            .and_then(|kind| kind.get_mut((which & 15) as usize))
            .context(MISCOUNT)? = codes;
        data = values.as_slice();
    }
    Ok(())
}

/// The data of a scan as bits, up to the next marker.
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
    held: u32,
    count: u8,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Bits {
            data,
            at: 0,
            held: 0,
            count: 0,
        }
    }

    fn fill(&mut self) {
        while self.count <= 24 {
            let Some(&byte) = self.data.get(self.at) else {
                return;
            };
            if byte == 0xFF {
                // Followed by a 0 it is data, otherwise a marker.
                if self.data.get(self.at + 1) != Some(&0) {
                    return;
                }
                self.at += 1;
            }
            self.at += 1;
            self.held = (self.held << 8) | byte as u32;
            self.count += 8;
        }
    }

    fn pass(&mut self, bits: u8) -> Result<()> {
        self.fill();
        ensure!(self.count >= bits, MISCOUNT);
        self.count -= bits;
        Ok(())
    }

    fn code(&mut self, codes: &Codes) -> Result<u8> {
        self.fill();
        let next = if self.count >= 16 {
            self.held >> (self.count - 16)
        } else {
            self.held << (16 - self.count)
        };
        let (len, value) = codes[(next & 0xFFFF) as usize];
        ensure!(len > 0, MISCOUNT);
        self.pass(len)?;
        Ok(value)
    }

    fn pass_block(&mut self, dc: &Codes, ac: &Codes) -> Result<()> {
        let size = self.code(dc)?;
        ensure!(size <= 16, MISCOUNT);
        self.pass(size)?;
        let mut coefficient = 1;
        while coefficient < 64 {
            let code = self.code(ac)?;
            let (zeros, size) = (code >> 4, code & 15);
            if size == 0 && zeros < 15 {
                return Ok(());
            }
            coefficient += zeros as u32 + 1;
            self.pass(size)?;
        }
        ensure!(coefficient == 64, MISCOUNT);
        Ok(())
    }

    /// All that is left before the marker is what fills up the last byte.
    fn finish(&mut self) -> Result<()> {
        self.fill();
        ensure!(self.count < 8, MISCOUNT);
        self.count = 0;
        Ok(())
    }
}

/// Every chunk of a PNG has a checksum, the pixels' included.
fn verify_png(png: &[u8]) -> Result<()> {
    let mut rest = &png[8..];
    loop {
        let (len, chunk) = rest.split_first_chunk::<4>().context(CUT_SHORT)?;
        let len = u32::from_be_bytes(*len) as usize;
        let body = chunk.get(..len.saturating_add(4)).context(CUT_SHORT)?;
        let (crc, after) = chunk[body.len()..]
            .split_first_chunk::<4>()
            .context(CUT_SHORT)?;
        ensure!(
            crc32fast::hash(body) == u32::from_be_bytes(*crc),
            "A checksum in the file does not match"
        );
        if body.starts_with(b"IEND") {
            return Ok(());
        }
        rest = after;
    }
}

/// The strips of a TIFF this app wrote are zlib streams, which end in a checksum.
/// Returns false for a TIFF packed another way, which has to be decoded instead.
fn verify_tiff(bytes: &[u8]) -> Result<bool> {
    let mut tiff = tiff::decoder::Decoder::new(Cursor::new(bytes))?;
    let packed = tiff.find_tag_unsigned::<u16>(Tag::Compression)?;
    if packed != Some(CompressionMethod::Deflate.to_u16())
        || tiff.find_tag(Tag::StripOffsets)?.is_none()
    {
        return Ok(false);
    }
    let starts = tiff.get_tag_u64_vec(Tag::StripOffsets)?;
    let sizes = tiff.get_tag_u64_vec(Tag::StripByteCounts)?;
    for (start, size) in starts.into_iter().zip(sizes) {
        let strip = start
            .checked_add(size)
            .and_then(|end| bytes.get(start as usize..end as usize))
            .context(CUT_SHORT)?;
        std::io::copy(
            &mut flate2::read::ZlibDecoder::new(strip),
            &mut std::io::sink(),
        )?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use image::{Rgb, RgbImage};

    use super::*;
    use crate::imaging::{save_photo, save_rgb, Photo};

    /// Something with grain, so that every part of the file says something.
    fn picture() -> RgbImage {
        let mut seed = 7u32;
        RgbImage::from_fn(320, 240, |x, y| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let grain = (seed >> 16) as u8 % 40;
            Rgb([(x / 2) as u8 + grain, (y / 2) as u8 + grain, 60 + grain])
        })
    }

    fn deep_picture() -> Photo {
        let img = picture();
        Photo::Sixteen(image::ImageBuffer::from_fn(320, 240, |x, y| {
            Rgb(img.get_pixel(x, y).0.map(|v| v as u16 * 257 + 3))
        }))
    }

    #[test]
    fn a_damaged_file_is_told_from_a_sound_one() {
        let root = std::env::temp_dir().join(format!("pa_verify_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // What this app does not write itself, but a JPEG scan filed as it is may be.
        let foreign = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        for name in [
            "a.jpg",
            "a.tif",
            "a.png",
            "deep.tif",
            "deep.png",
            "subsampled-restarts.jpg",
            "progressive.jpg",
        ] {
            let path = root.join(name);
            if foreign.join(name).exists() {
                std::fs::copy(foreign.join(name), &path).unwrap();
            } else if name.starts_with("deep") {
                save_photo(&deep_picture(), &path).unwrap();
            } else {
                save_rgb(&picture(), &path).unwrap();
            }
            verify(&path).unwrap_or_else(|e| panic!("{name}: {e:#}"));
            // The metadata the app writes into every copy does not disturb it.
            crate::exif::write_provenance(
                &path,
                "1978/SCAN_0001.jpg",
                crate::dates::PhotoDate::new(Some(1978), Some(6), crate::dates::Precision::Exact),
                Some("Oma in Bühl"),
                &["Rosa Bühler".into()],
                None,
            );
            verify(&path).unwrap_or_else(|e| panic!("{name} with metadata: {e:#}"));

            let whole = std::fs::read(&path).unwrap();
            let flagged = |bytes: &[u8]| {
                std::fs::write(&path, bytes).unwrap();
                !matches!(std::panic::catch_unwind(|| verify(&path)), Ok(Ok(())))
            };
            // A TIFF ends with metadata, which has no checksum. The picture is before it.
            let end = if name.ends_with("tif") { 4096 } else { 1 };
            for cut in [
                0,
                1,
                10,
                whole.len() / 3,
                whole.len() / 2,
                whole.len() - end,
            ] {
                assert!(flagged(&whole[..cut]), "{name} cut to {cut}");
            }
            // The last block of the file was never written to the disk.
            let lost = whole.len() - end.max(whole.len() / 8);
            let mut bytes = whole.clone();
            bytes[lost..].fill(0);
            assert!(flagged(&bytes), "{name} without its last block");
            // The decoder is all that looks at a progressive JPEG, and it fills holes.
            if name != "progressive.jpg" {
                let mut bytes = whole.clone();
                let middle = bytes.len() * 2 / 3;
                bytes[middle..middle + 64].fill(0);
                assert!(flagged(&bytes), "{name} with a hole");
            }
            if !name.ends_with("jpg") {
                for at in [whole.len() / 3, whole.len() / 2] {
                    let mut bytes = whole.clone();
                    bytes[at] ^= 0x10;
                    assert!(flagged(&bytes), "{name} with a bit flipped at {at}");
                }
            }
            assert!(!flagged(&whole), "{name} whole again");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
