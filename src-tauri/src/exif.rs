use std::path::Path;

use anyhow::{ensure, Result};

use crate::dates::PhotoDate;
use crate::imaging::ArchiveFormat;
use crate::places::Place;

/// Read the EXIF orientation tag (1..8) if present. A HEIC has none to apply: its
/// decoder already turns the photo the way the file says.
pub fn read_orientation(path: &Path) -> Option<u16> {
    if crate::heic::is_heif(path) {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(file);
    let exif = ::exif::Reader::new()
        .read_from_container(&mut reader)
        .ok()?;
    let field = exif.get_field(::exif::Tag::Orientation, ::exif::In::PRIMARY)?;
    field.value.get_uint(0).map(|v| v as u16)
}

const DOCUMENT_NAME: u16 = 0x010d;
const XP_COMMENT: u16 = 0x9c9c;
const XP_KEYWORDS: u16 = 0x9c9e;
const XP_SUBJECT: u16 = 0x9c9f;
const XMP_TIFF_TAG: u16 = 0x02bc;
const XMP_JPEG_HEADER: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const XMP_PNG_KEYWORD: &[u8] = b"XML:com.adobe.xmp\0";
/// What an XMP packet may be for the JPEG segment that holds it to fit.
const XMP_MAX: usize = 0xffff - XMP_JPEG_HEADER.len() - 2;
/// Tells the XMP packets this app wrote from those another program did: only
/// its own are ever replaced or removed.
const XMP_OWNER: &str = "x:xmptk=\"Photo Archiver\"";

fn is_ours(packet: &[u8]) -> bool {
    packet
        .windows(XMP_OWNER.len())
        .any(|w| w == XMP_OWNER.as_bytes())
}

fn escape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\n' | '\t' => out.push(c),
            c if c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}') => {}
            c => out.push(c),
        }
    }
    out
}

/// One XMP property that holds a list of texts.
fn xmp_list(property: &str, kind: &str, items: impl IntoIterator<Item = String>) -> String {
    let items: String = items
        .into_iter()
        .map(|item| format!("<rdf:li>{}</rdf:li>", escape_xml(&item)))
        .collect();
    format!("<{property}><rdf:{kind}>{items}</rdf:{kind}></{property}>\n")
}

/// Where the faces of a photo are, as the photo is now.
#[derive(Debug, Clone, PartialEq)]
pub struct FaceRegions {
    /// The size in pixels of the picture the boxes are fractions of, as it is
    /// shown (turned the way its EXIF says).
    pub width: u32,
    pub height: u32,
    pub faces: Vec<FaceRegion>,
}

/// A named face: its box as fractions of the picture, from the top left corner.
#[derive(Debug, Clone, PartialEq)]
pub struct FaceRegion {
    pub name: String,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

const MWG_NAMESPACES: &str = " xmlns:mwg-rs=\"http://www.metadataworkinggroup.com/schemas/regions/\" xmlns:stDim=\"http://ns.adobe.com/xap/1.0/sType/Dimensions#\" xmlns:stArea=\"http://ns.adobe.com/xmp/sType/Area#\"";

fn escape_attribute(text: &str) -> String {
    escape_xml(text)
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// The faces as the Metadata Working Group writes them (`mwg-rs:Regions`, read by
/// digiKam, Immich, Lightroom and exiftool): the centre and size of each box as
/// fractions of the picture, the name, and the size of the picture they apply to.
fn mwg_regions(regions: &FaceRegions) -> String {
    let faces: String = regions
        .faces
        .iter()
        .map(|f| {
            format!(
                "<rdf:li><rdf:Description mwg-rs:Name=\"{}\" mwg-rs:Type=\"Face\">\
                 <mwg-rs:Area stArea:x=\"{:.5}\" stArea:y=\"{:.5}\" stArea:w=\"{:.5}\" stArea:h=\"{:.5}\" stArea:unit=\"normalized\"/>\
                 </rdf:Description></rdf:li>",
                escape_attribute(&f.name),
                f.x + f.w / 2.0,
                f.y + f.h / 2.0,
                f.w,
                f.h
            )
        })
        .collect();
    format!(
        "<mwg-rs:Regions rdf:parseType=\"Resource\">\
         <mwg-rs:AppliedToDimensions stDim:w=\"{}\" stDim:h=\"{}\" stDim:unit=\"pixel\"/>\
         <mwg-rs:RegionList><rdf:Bag>{faces}</rdf:Bag></mwg-rs:RegionList>\
         </mwg-rs:Regions>\n",
        regions.width, regions.height
    )
}

/// The size a file's picture is shown at, turned the way its EXIF says.
fn shown_size(path: &Path) -> Option<(u32, u32)> {
    let (w, h) = image::image_dimensions(path).ok()?;
    Some(match read_orientation(path) {
        Some(5..=8) => (h, w),
        _ => (w, h),
    })
}

/// An XMP packet with the caption as `dc:description`, the property photo
/// libraries read as a photo's description, and the people as
///  - `dc:subject`, the keywords almost every program reads (Windows and Apple
///    Photos show them as tags, digiKam as tags),
///  - `Iptc4xmpExt:PersonInImage`, the property made for the people in a photo,
///  - `digiKam:TagsList`, the tags Immich imports (it does not read `dc:subject`).
///
/// The place goes in as `Iptc4xmpCore:Location`, the place named, and
/// `photoshop:City`, `photoshop:State` and `photoshop:Country`, which photo
/// libraries show as where a photo was taken, for what is known of them.
///
/// With `regions`, where the named faces are (see `mwg_regions`).
///
/// A tag list is a path, so a `/` in a name must not be one there.
fn xmp_packet(
    caption: Option<&str>,
    people: &[String],
    place: Option<&Place>,
    regions: Option<&FaceRegions>,
) -> Vec<u8> {
    let mut namespaces = String::from(" xmlns:dc=\"http://purl.org/dc/elements/1.1/\"");
    let mut props = String::new();
    if let Some(caption) = caption {
        let text = escape_xml(caption);
        props.push_str(&format!(
            "<dc:description><rdf:Alt><rdf:li xml:lang=\"x-default\">{text}</rdf:li></rdf:Alt></dc:description>\n"
        ));
    }
    if !people.is_empty() {
        namespaces.push_str(" xmlns:Iptc4xmpExt=\"http://iptc.org/std/Iptc4xmpExt/2008-02-29/\"");
        namespaces.push_str(" xmlns:digiKam=\"http://www.digikam.org/ns/1.0/\"");
        let names = || people.iter().cloned();
        props.push_str(&xmp_list("dc:subject", "Bag", names()));
        props.push_str(&xmp_list("Iptc4xmpExt:PersonInImage", "Bag", names()));
        props.push_str(&xmp_list(
            "digiKam:TagsList",
            "Seq",
            names().map(|n| n.replace('/', "\u{2215}")),
        ));
    }
    if let Some(place) = place {
        namespaces.push_str(" xmlns:photoshop=\"http://ns.adobe.com/photoshop/1.0/\"");
        namespaces.push_str(" xmlns:Iptc4xmpCore=\"http://iptc.org/std/Iptc4xmpCore/1.0/xmlns/\"");
        let known = [
            ("photoshop:City", &place.city),
            ("photoshop:State", &place.state),
            ("photoshop:Country", &place.country),
        ];
        for (property, text) in known {
            if let Some(text) = text {
                props.push_str(&format!("<{property}>{}</{property}>\n", escape_xml(text)));
            }
        }
        props.push_str(&format!(
            "<Iptc4xmpCore:Location>{}</Iptc4xmpCore:Location>\n",
            escape_xml(&place.name)
        ));
    }
    if let Some(regions) = regions {
        namespaces.push_str(MWG_NAMESPACES);
        props.push_str(&mwg_regions(regions));
    }
    format!(
        "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n\
         <x:xmpmeta xmlns:x=\"adobe:ns:meta/\" {XMP_OWNER}>\n\
         <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n\
         <rdf:Description rdf:about=\"\"{namespaces}>\n\
         {props}\
         </rdf:Description>\n\
         </rdf:RDF>\n\
         </x:xmpmeta>\n\
         <?xpacket end=\"w\"?>"
    )
    .into_bytes()
}

/// Text as the Windows tags (XPComment, XPSubject) hold it: UTF-16, little endian.
fn utf16le(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// Put the entries of IFD0 in ascending order of tag, as TIFF asks of them and
/// readers that search the table need. little_exif adds the pointer to the Exif
/// IFD last, which leaves it behind the Windows tags. `tiff` starts at the TIFF
/// header; the entries only move, so the offsets they hold stay right. Returns
/// whether anything moved.
fn sort_ifd0(tiff: &mut [u8]) -> bool {
    let little = match tiff.get(..4) {
        Some([b'I', b'I', 42, 0]) => true,
        Some([b'M', b'M', 0, 42]) => false,
        _ => return false,
    };
    let read16 = |b: &[u8]| {
        let b = [b[0], b[1]];
        if little {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        }
    };
    let Some(offset) = tiff.get(4..8).map(|b| {
        let b = [b[0], b[1], b[2], b[3]];
        (if little {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        }) as usize
    }) else {
        return false;
    };
    let Some(count) = tiff.get(offset..offset + 2).map(read16) else {
        return false;
    };
    let Some(table) = tiff.get_mut(offset + 2..offset + 2 + count as usize * 12) else {
        return false;
    };
    let before: Vec<&[u8]> = table.chunks_exact(12).collect();
    let mut rows = before.clone();
    rows.sort_by_key(|row| read16(row));
    if rows == before {
        return false;
    }
    let sorted: Vec<u8> = rows.concat();
    table.copy_from_slice(&sorted);
    true
}

/// Finish a TIFF file little_exif wrote: its metadata `len` bytes long. little_exif
/// does not shorten a file whose metadata got smaller, so the end of the old one
/// (with a caption that was cleared) is cut off. The IFD0 is put in order, see
/// `sort_ifd0`.
fn finish_tiff(path: &Path, len: usize) -> Result<()> {
    let mut tiff = std::fs::read(path)?;
    let cut = tiff.len() > len;
    tiff.truncate(len);
    if sort_ifd0(&mut tiff) || cut {
        std::fs::write(path, tiff)?;
    }
    Ok(())
}

struct JpegHead {
    /// The TIFF block of the Exif segment.
    exif: Option<std::ops::Range<usize>>,
    /// Where an XMP segment goes: after the JFIF and Exif segments.
    insert_at: usize,
    /// The XMP segments this app wrote.
    ours: Vec<std::ops::Range<usize>>,
    /// Whether another program's XMP segment is there.
    foreign: bool,
}

fn scan_jpeg(jpg: &[u8]) -> Result<JpegHead> {
    ensure!(jpg.starts_with(&[0xff, 0xd8]), "not a JPEG");
    let mut head = JpegHead {
        exif: None,
        insert_at: 2,
        ours: Vec::new(),
        foreign: false,
    };
    let (mut at, mut leading) = (2, true);
    while at + 4 <= jpg.len() && jpg[at] == 0xff {
        let marker = jpg[at + 1];
        if marker == 0xda || marker == 0xd9 {
            break;
        }
        let end = at + 2 + u16::from_be_bytes([jpg[at + 2], jpg[at + 3]]) as usize;
        ensure!(end >= at + 4 && end <= jpg.len(), "damaged JPEG");
        let data = &jpg[at + 4..end];
        if marker == 0xe1 && data.starts_with(XMP_JPEG_HEADER) {
            if is_ours(data) {
                head.ours.push(at..end);
            } else {
                head.foreign = true;
            }
        } else {
            let exif = marker == 0xe1 && data.starts_with(b"Exif\0\0");
            if exif && head.exif.is_none() {
                head.exif = Some(at + 10..end);
            }
            if leading && (marker == 0xe0 || exif) {
                head.insert_at = end;
            } else {
                leading = false;
            }
        }
        at = end;
    }
    Ok(head)
}

/// Write `md` into the JPEG, and `packet` as its XMP segment, or with `None` take
/// this app's XMP out. XMP written by another program is left as it is, and then
/// not added to. The entries of the Exif segment are put in order on the way.
/// The file is written whole: little_exif's own write does not shorten a file
/// whose metadata got smaller and leaves the end of the old one behind.
fn write_jpeg(
    path: &Path,
    md: &little_exif::metadata::Metadata,
    packet: Option<&[u8]>,
) -> Result<()> {
    let mut jpg = std::fs::read(path)?;
    md.write_to_vec(&mut jpg, little_exif::filetype::FileExtension::JPEG)?;
    let head = scan_jpeg(&jpg)?;
    if let Some(r) = head.exif.clone() {
        sort_ifd0(&mut jpg[r]);
    }
    for r in head.ours.iter().rev() {
        jpg.drain(r.clone());
    }
    if let (Some(packet), false) = (packet, head.foreign) {
        let len = XMP_JPEG_HEADER.len() + packet.len() + 2;
        ensure!(
            len <= 0xffff,
            "caption and people too long for an XMP segment"
        );
        let mut segment = vec![0xff, 0xe1];
        segment.extend_from_slice(&(len as u16).to_be_bytes());
        segment.extend_from_slice(XMP_JPEG_HEADER);
        segment.extend_from_slice(packet);
        let at = scan_jpeg(&jpg)?.insert_at;
        jpg.splice(at..at, segment);
    }
    std::fs::write(path, jpg)?;
    Ok(())
}

/// Replace the EXIF of a PNG with `exif`, in a standard `eXIf` chunk after the
/// header, and its XMP with `xmp` the same way (see `write_jpeg`).
/// little_exif writes PNG EXIF as an ImageMagick-style text chunk, which most
/// readers do not look at.
fn write_png_meta(path: &Path, exif: &[u8], xmp: Option<&[u8]>) -> Result<()> {
    let png = std::fs::read(path)?;
    ensure!(png.len() >= 8, "not a PNG");
    let mut chunks = Vec::new();
    let mut at = 8;
    while at + 12 <= png.len() {
        let len = u32::from_be_bytes(png[at..at + 4].try_into()?) as usize;
        let end = at + 12 + len;
        ensure!(end <= png.len(), "truncated PNG");
        chunks.push((at, end));
        at = end;
    }
    // Some(true): an XMP chunk of this app's; Some(false): of another program's.
    let xmp_owner = |at: usize, end: usize| {
        let data = &png[at + 8..end - 4];
        (&png[at + 4..at + 8] == b"iTXt" && data.starts_with(XMP_PNG_KEYWORD))
            .then(|| is_ours(data))
    };
    let foreign = chunks
        .iter()
        .any(|&(at, end)| xmp_owner(at, end) == Some(false));
    let mut out = Vec::with_capacity(png.len() + exif.len() + 12);
    out.extend_from_slice(&png[..8]);
    for (at, end) in chunks {
        let kind = &png[at + 4..at + 8];
        let old_exif = kind == b"eXIf"
            || (kind == b"zTXt" && png[at + 8..end].starts_with(b"Raw profile type exif\0"));
        if !old_exif && xmp_owner(at, end) != Some(true) {
            out.extend_from_slice(&png[at..end]);
        }
        if kind == b"IHDR" {
            push_png_chunk(&mut out, b"eXIf", exif);
            if let (Some(packet), false) = (xmp, foreign) {
                let mut data = XMP_PNG_KEYWORD.to_vec();
                // Not compressed, no language, no translated keyword.
                data.extend_from_slice(&[0, 0, 0, 0]);
                data.extend_from_slice(packet);
                push_png_chunk(&mut out, b"iTXt", &data);
            }
        }
    }
    std::fs::write(path, out)?;
    Ok(())
}

fn push_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let mut chunk = kind.to_vec();
    chunk.extend_from_slice(data);
    out.extend_from_slice(&chunk);
    out.extend_from_slice(&crc32fast::hash(&chunk).to_be_bytes());
}

/// What marks the GPS entries as this app's, as the name of the method that
/// found the position (`GPSProcessingMethod`, a text with its character set in
/// front): only entries that say so are ever taken out again, and a scan's own
/// are left alone.
const GPS_METHOD: &[u8] = b"ASCII\0\0\0Photo Archiver";

/// A coordinate in the three rationals EXIF holds one in, degrees, minutes and
/// seconds, exact to a millionth of a degree.
fn degrees_minutes_seconds(value: f64) -> Vec<little_exif::rational::uR64> {
    use little_exif::rational::uR64;
    let micro = (value.abs() * 1e6).round() as u64;
    let minutes = (micro % 1_000_000) * 60;
    let seconds = (minutes % 1_000_000) * 60;
    vec![
        uR64 {
            nominator: (micro / 1_000_000) as u32,
            denominator: 1,
        },
        uR64 {
            nominator: (minutes / 1_000_000) as u32,
            denominator: 1,
        },
        uR64 {
            nominator: seconds as u32,
            denominator: 1_000_000,
        },
    ]
}

/// Take every entry out of the GPS directory.
fn clear_gps(md: &mut little_exif::metadata::Metadata) {
    use little_exif::ifd::ExifTagGroup;
    let tags: Vec<u16> = md
        .get_ifd(ExifTagGroup::GPS, 0)
        .map(|ifd| ifd.get_tags().iter().map(|t| t.as_u16()).collect())
        .unwrap_or_default();
    for tag in tags {
        md.remove_tag_by_hex_group(tag, ExifTagGroup::GPS);
    }
}

/// The metadata without a GPS directory that has nothing left in it. (little_exif
/// has no way to drop one, and an empty one would stay in the file.)
fn without_empty_gps(md: little_exif::metadata::Metadata) -> little_exif::metadata::Metadata {
    use little_exif::ifd::ExifTagGroup;
    if !md
        .get_ifd(ExifTagGroup::GPS, 0)
        .is_some_and(|ifd| ifd.get_tags().is_empty())
    {
        return md;
    }
    let mut out = little_exif::metadata::Metadata::new();
    for ifd in md.get_ifds() {
        if ifd.get_ifd_type() == ExifTagGroup::GPS {
            continue;
        }
        let into = out.get_ifd_mut(ifd.get_ifd_type(), ifd.get_generic_ifd_nr());
        for tag in ifd.get_tags() {
            into.set_tag(tag.clone());
        }
    }
    out
}

/// Best-effort: write provenance (source path), a synthetic capture date and the
/// caption while preserving any EXIF already present on the file.
///
/// EXIF cannot say "around 1975", so a circa date is written as January of that
/// year and a decade as January of its first year, which keeps photo libraries
/// sorting it right. The provenance note then says what the date really is.
///
/// Photo libraries show `ImageDescription` as the photo's description, so with a
/// caption that holds the caption alone, and the note moves to `DocumentName`
/// (the document an image was scanned from), which no library shows as a
/// description. Without a caption `ImageDescription` holds the note, as it always
/// did. The caption is also written where readers that do not look at
/// `ImageDescription` do: in XMP as `dc:description` (UTF-8, in every format)
/// and in the UTF-16 Windows tags `XPComment` and `XPSubject`, since Windows reads
/// `ImageDescription` as ANSI text.
///
/// The people go into the same XMP packet (see `xmp_packet`) and, `;` between
/// them, into `XPKeywords`, which Windows shows as the photo's tags. Without
/// people this app's own `XPKeywords` and keywords are taken out again.
///
/// The place goes into the XMP packet too, and when its position is known into
/// the EXIF GPS entries (latitude and longitude, WGS-84), marked as this app's
/// by `GPS_METHOD`. They replace the GPS entries a scan had: a photo has one
/// position. Without a place, or without a position, the scan's are kept; this
/// app's own are taken out again, and the scan's are not put back.
pub fn write_provenance(
    path: &Path,
    source: &str,
    date: PhotoDate,
    caption: Option<&str>,
    people: &[String],
    place: Option<&Place>,
) {
    write_provenance_with(path, source, date, caption, people, place, None);
}

/// `write_provenance`, with the named faces of the photo written as MWG face
/// regions in the XMP packet. They are only written when the picture in the file
/// is the size they apply to; a file that changed under them gets none. Regions
/// that were in the file are always replaced, so a call without them takes them
/// out: that is what a photo that was turned or cropped needs.
pub fn write_provenance_with(
    path: &Path,
    source: &str,
    date: PhotoDate,
    caption: Option<&str>,
    people: &[String],
    place: Option<&Place>,
    regions: Option<&FaceRegions>,
) {
    use little_exif::exif_tag::ExifTag;
    use little_exif::ifd::ExifTagGroup;
    use little_exif::metadata::Metadata;

    let format = ArchiveFormat::of(path);
    // Start from the file's existing metadata so we don't discard tags the
    // scanner or a previous run wrote; fall back to empty if it has none.
    let mut md = Metadata::new_from_path(path).unwrap_or_else(|_| Metadata::new());
    let note = match date.note() {
        Some(note) => format!("Source: {source}; date: {note}"),
        None => format!("Source: {source}"),
    };
    let caption = caption.map(str::trim).filter(|c| !c.is_empty());
    let group = ExifTagGroup::GENERIC;
    let unknown_bytes = |tag| ExifTag::UnknownINT8U(Vec::new(), tag, group);
    // The Windows tags are only taken out of a file this app wrote before.
    let ours = md
        .get_tag(&ExifTag::Software(String::new()))
        .next()
        .is_some_and(|t| {
            t.value_as_u8_vec(&md.get_endian())
                .starts_with(b"Photo Archiver")
        });
    md.set_tag(ExifTag::UnknownSTRING(note.clone(), DOCUMENT_NAME, group));
    let regions =
        regions.filter(|r| !r.faces.is_empty() && shown_size(path) == Some((r.width, r.height)));
    let mut xmp = (caption.is_some() || !people.is_empty() || place.is_some() || regions.is_some())
        .then(|| xmp_packet(caption, people, place, regions));
    // A packet that does not fit its segment is left without the regions.
    if xmp.as_ref().is_some_and(|p| p.len() > XMP_MAX) && regions.is_some() {
        xmp = Some(xmp_packet(caption, people, place, None));
    }
    if people.is_empty() {
        if ours {
            md.remove_tag(unknown_bytes(XP_KEYWORDS));
        }
    } else {
        md.set_tag(ExifTag::UnknownINT8U(
            utf16le(&people.join(";")),
            XP_KEYWORDS,
            group,
        ));
    }
    match caption {
        Some(caption) => {
            md.set_tag(ExifTag::ImageDescription(caption.to_string()));
            for tag in [XP_COMMENT, XP_SUBJECT] {
                md.set_tag(ExifTag::UnknownINT8U(utf16le(caption), tag, group));
            }
        }
        None => {
            md.set_tag(ExifTag::ImageDescription(note));
            if ours {
                for tag in [XP_COMMENT, XP_SUBJECT] {
                    md.remove_tag(unknown_bytes(tag));
                }
            }
        }
    }
    md.set_tag(ExifTag::Software("Photo Archiver".to_string()));
    let gps_ours = md
        .get_tag_by_hex(0x001b, Some(ExifTagGroup::GPS))
        .next()
        .is_some_and(|t| {
            t.value_as_u8_vec(&md.get_endian())
                .ends_with(b"Photo Archiver")
        });
    match place.and_then(Place::position) {
        Some((lat, lon)) => {
            clear_gps(&mut md);
            md.set_tag(ExifTag::GPSVersionID(vec![2, 3, 0, 0]));
            md.set_tag(ExifTag::GPSLatitudeRef(
                if lat < 0.0 { "S" } else { "N" }.into(),
            ));
            md.set_tag(ExifTag::GPSLatitude(degrees_minutes_seconds(lat)));
            md.set_tag(ExifTag::GPSLongitudeRef(
                if lon < 0.0 { "W" } else { "E" }.into(),
            ));
            md.set_tag(ExifTag::GPSLongitude(degrees_minutes_seconds(lon)));
            md.set_tag(ExifTag::GPSMapDatum("WGS-84".into()));
            md.set_tag(ExifTag::GPSProcessingMethod(GPS_METHOD.to_vec()));
        }
        None if gps_ours => {
            clear_gps(&mut md);
            md = without_empty_gps(md);
        }
        None => {}
    }
    if let Some(y) = date.year {
        let m = date.month.unwrap_or(1);
        md.set_tag(ExifTag::DateTimeOriginal(format!(
            "{y:04}:{m:02}:01 00:00:00"
        )));
    }
    if format == ArchiveFormat::Tiff {
        let endian = md.get_endian();
        let theirs = md
            .get_tag_by_hex(XMP_TIFF_TAG, Some(group))
            .next()
            .map(|t| t.value_as_u8_vec(&endian));
        match (&xmp, theirs) {
            (_, Some(old)) if !is_ours(&old) => {}
            (Some(packet), _) => {
                md.set_tag(ExifTag::UnknownINT8U(packet.clone(), XMP_TIFF_TAG, group))
            }
            (None, _) => {
                md.remove_tag(unknown_bytes(XMP_TIFF_TAG));
            }
        }
    }
    match format {
        ArchiveFormat::Png => {
            let _ = md.encode().map_err(Into::into).and_then(|mut e| {
                sort_ifd0(&mut e);
                write_png_meta(path, &e, xmp.as_deref())
            });
        }
        ArchiveFormat::Jpeg => {
            let _ = write_jpeg(path, &md, xmp.as_deref());
        }
        ArchiveFormat::Tiff => {
            if md.write_to_file(path).is_ok() {
                let _ = md
                    .encode()
                    .map_err(Into::into)
                    .and_then(|whole| finish_tiff(path, whole.len()));
            }
        }
    }
}

/// Words a scanner or editor leaves in a description that nobody wrote.
const NOT_A_CAPTION: &[&str] = &[
    "scan",
    "camera",
    "digital",
    "epson",
    "canon",
    "nikon",
    "olympus",
    "sony",
    "kodak",
    "fuji",
    "hewlett",
    "packard",
    "lexmark",
    "brother",
    "xerox",
    "ricoh",
    "konica",
    "minolta",
    "pentax",
    "casio",
    "panasonic",
    "samsung",
    "apple",
    "iphone",
    "microsoft",
    "adobe",
    "photoshop",
    "gimp",
    "vuescan",
    "silverfast",
    "irfanview",
    "created",
    "generated",
    "untitled",
    "unknown",
    "copyright",
    "image",
    "picture",
    ".jpg",
    ".jpeg",
    ".tif",
];

/// What a scan's `ImageDescription` says if it reads like something a person
/// wrote: at least two words, not a scanner's or program's name, a file name or
/// padding, and not what this app wrote itself. Being sure matters more than
/// finding every one.
fn real_description(raw: &[u8]) -> Option<String> {
    let text = match std::str::from_utf8(raw) {
        Ok(text) => text.to_string(),
        Err(_) => raw.iter().map(|&b| b as char).collect(),
    };
    let text: String = text
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .collect();
    let text = text.trim();
    let lower = text.to_lowercase();
    let reads_like_text = text.chars().filter(|c| c.is_alphabetic()).count() >= 3
        && text.split_whitespace().count() >= 2
        && !lower.starts_with("source:")
        && !NOT_A_CAPTION.iter().any(|w| lower.contains(w));
    reads_like_text.then(|| text.to_string())
}

/// The caption a JPEG scan already carries in its EXIF, if there is one. Only
/// JPEGs are read: the file is not loaded whole.
pub fn read_caption(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?;
    if !(ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg")) {
        return None;
    }
    let mut reader = std::io::BufReader::new(std::fs::File::open(path).ok()?);
    let exif = ::exif::Reader::new()
        .read_from_container(&mut reader)
        .ok()?;
    match &exif
        .get_field(::exif::Tag::ImageDescription, ::exif::In::PRIMARY)?
        .value
    {
        ::exif::Value::Ascii(v) => real_description(v.first()?),
        _ => None,
    }
}

/// The face regions in the XMP of a file, read without the code that writes them.
#[cfg(test)]
pub(crate) fn read_face_regions(path: &Path) -> Option<FaceRegions> {
    let bytes = std::fs::read(path).unwrap();
    let find = |from: usize, needle: &str| {
        bytes[from..]
            .windows(needle.len())
            .position(|w| w == needle.as_bytes())
            .map(|p| p + from)
    };
    let attribute = |text: &str, name: &str| {
        let at = text.find(&format!("{name}=\""))? + name.len() + 2;
        let value = &text[at..at + text[at..].find('"')?];
        Some(
            value
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&amp;", "&"),
        )
    };
    let start = find(0, "<mwg-rs:Regions")?;
    let end = find(start, "</mwg-rs:Regions>")?;
    let text = String::from_utf8(bytes[start..end].to_vec()).unwrap();
    let number = |t: &str, name: &str| attribute(t, name).unwrap().parse::<f32>().unwrap();
    let faces = text
        .split("<rdf:li>")
        .skip(1)
        .map(|li| {
            let (w, h) = (number(li, "stArea:w"), number(li, "stArea:h"));
            assert_eq!(attribute(li, "mwg-rs:Type").as_deref(), Some("Face"));
            assert_eq!(attribute(li, "stArea:unit").as_deref(), Some("normalized"));
            FaceRegion {
                name: attribute(li, "mwg-rs:Name").unwrap(),
                x: number(li, "stArea:x") - w / 2.0,
                y: number(li, "stArea:y") - h / 2.0,
                w,
                h,
            }
        })
        .collect();
    assert_eq!(attribute(&text, "stDim:unit").as_deref(), Some("pixel"));
    Some(FaceRegions {
        width: attribute(&text, "stDim:w")?.parse().unwrap(),
        height: attribute(&text, "stDim:h")?.parse().unwrap(),
        faces,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dates::Precision;
    use image::{Rgb, RgbImage};
    use little_exif::exif_tag::ExifTag;
    use little_exif::metadata::Metadata;

    fn text(path: &Path, tag: ::exif::Tag) -> Option<String> {
        let mut reader = std::io::BufReader::new(std::fs::File::open(path).unwrap());
        let exif = ::exif::Reader::new()
            .read_from_container(&mut reader)
            .unwrap();
        match &exif.get_field(tag, ::exif::In::PRIMARY)?.value {
            ::exif::Value::Ascii(v) => Some(String::from_utf8_lossy(&v[0]).into_owned()),
            _ => None,
        }
    }

    #[test]
    fn rough_dates_keep_a_sortable_date_and_say_what_they_are() {
        let dir = std::env::temp_dir().join(format!("pa_exif_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.jpg");
        crate::imaging::save_rgb(&RgbImage::from_pixel(8, 8, Rgb([90, 120, 150])), &path).unwrap();
        let mut md = Metadata::new();
        md.set_tag(ExifTag::Make("Epson".to_string()));
        md.write_to_file(&path).unwrap();

        let date = |y, m, p| PhotoDate::new(y, m, p);
        let read = || {
            (
                text(&path, ::exif::Tag::DateTimeOriginal),
                text(&path, ::exif::Tag::ImageDescription),
            )
        };
        let stamp = |s: &str| Some(s.to_string());

        write_provenance(
            &path,
            "a/1.jpg",
            date(Some(1978), Some(6), Precision::Exact),
            None,
            &[],
            None,
        );
        assert_eq!(
            read(),
            (stamp("1978:06:01 00:00:00"), stamp("Source: a/1.jpg"))
        );

        write_provenance(
            &path,
            "a/1.jpg",
            date(Some(1975), None, Precision::Circa),
            None,
            &[],
            None,
        );
        assert_eq!(
            read(),
            (
                stamp("1975:01:01 00:00:00"),
                stamp("Source: a/1.jpg; date: circa 1975")
            )
        );

        write_provenance(
            &path,
            "a/1.jpg",
            date(Some(1975), None, Precision::Decade),
            None,
            &[],
            None,
        );
        assert_eq!(
            read(),
            (
                stamp("1970:01:01 00:00:00"),
                stamp("Source: a/1.jpg; date: 1970s")
            )
        );

        // Back to an exact year: the note about the rough date goes with it.
        write_provenance(
            &path,
            "a/1.jpg",
            date(Some(1975), None, Precision::Exact),
            None,
            &[],
            None,
        );
        assert_eq!(
            read(),
            (stamp("1975:01:01 00:00:00"), stamp("Source: a/1.jpg"))
        );

        // Tags written by the scanner survive every rewrite.
        assert_eq!(text(&path, ::exif::Tag::Make), stamp("Epson"));
        assert_eq!(text(&path, ::exif::Tag::Software), stamp("Photo Archiver"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn provenance_is_written_to_every_archive_format_and_the_pixels_stay() {
        use crate::imaging::{open_rgb, save_rgb, ArchiveFormat};

        let dir = std::env::temp_dir().join(format!("pa_exif_fmt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let img = RgbImage::from_fn(70, 50, |x, y| {
            Rgb([(x * 3 + y) as u8, ((x ^ y) * 4) as u8, (x * y % 251) as u8])
        });
        let stamp = |s: &str| Some(s.to_string());
        for format in [ArchiveFormat::Tiff, ArchiveFormat::Png] {
            let path = dir.join(format!("a.{}", format.ext()));
            save_rgb(&img, &path).unwrap();
            let mut md = Metadata::new_from_path(&path).unwrap_or_else(|_| Metadata::new());
            md.set_tag(ExifTag::Make("Epson".to_string()));
            md.write_to_file(&path).unwrap();

            write_provenance(
                &path,
                "1978/a.jpg",
                PhotoDate::new(Some(1978), Some(6), Precision::Exact),
                None,
                &[],
                None,
            );
            assert_eq!(
                text(&path, ::exif::Tag::DateTimeOriginal),
                stamp("1978:06:01 00:00:00"),
                "{format:?}"
            );
            assert_eq!(
                text(&path, ::exif::Tag::ImageDescription),
                stamp("Source: 1978/a.jpg"),
                "{format:?}"
            );
            assert_eq!(text(&path, ::exif::Tag::Make), stamp("Epson"), "{format:?}");
            assert_eq!(open_rgb(&path).unwrap(), img, "{format:?} pixels");

            write_provenance(
                &path,
                "1978/a.jpg",
                PhotoDate::new(Some(1975), None, Precision::Circa),
                None,
                &[],
                None,
            );
            assert_eq!(
                text(&path, ::exif::Tag::ImageDescription),
                stamp("Source: 1978/a.jpg; date: circa 1975"),
                "{format:?}"
            );
            assert_eq!(
                open_rgb(&path).unwrap(),
                img,
                "{format:?} pixels after a rewrite"
            );
            assert_eq!(ArchiveFormat::of(&path), format);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    const CAPTION: &str =
        "Oma Rosa & Tante Heidi vor dem Haus in Thun <Konfirmation>\nZweite Zeile: ä ö ü é";

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pa_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn photo() -> RgbImage {
        RgbImage::from_fn(70, 50, |x, y| {
            Rgb([(x * 3 + y) as u8, ((x ^ y) * 4) as u8, (x * y % 251) as u8])
        })
    }

    /// A file in `format` with a tag from the scanner, as filed before any caption.
    fn filed(dir: &Path, format: ArchiveFormat) -> std::path::PathBuf {
        let path = dir.join(format!("a.{}", format.ext()));
        crate::imaging::save_rgb(&photo(), &path).unwrap();
        let mut md = Metadata::new_from_path(&path).unwrap_or_else(|_| Metadata::new());
        md.set_tag(ExifTag::Make("Epson".to_string()));
        md.write_to_file(&path).unwrap();
        path
    }

    const ALL: [ArchiveFormat; 3] = [ArchiveFormat::Jpeg, ArchiveFormat::Tiff, ArchiveFormat::Png];

    fn circa() -> PhotoDate {
        PhotoDate::new(Some(1975), None, Precision::Circa)
    }

    /// The raw value of an EXIF tag, read with the reader of the other tests.
    fn raw(path: &Path, tag: u16) -> Option<Vec<u8>> {
        let mut reader = std::io::BufReader::new(std::fs::File::open(path).unwrap());
        let exif = ::exif::Reader::new()
            .read_from_container(&mut reader)
            .unwrap();
        let field = exif.get_field(::exif::Tag(::exif::Context::Tiff, tag), ::exif::In::PRIMARY)?;
        match &field.value {
            ::exif::Value::Byte(v) => Some(v.clone()),
            ::exif::Value::Ascii(v) => Some(v[0].clone()),
            _ => None,
        }
    }

    fn windows_text(bytes: &[u8]) -> String {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0)
            .collect();
        String::from_utf16(&units).unwrap()
    }

    /// The XMP packet in a file, found without the code that writes it.
    fn xmp_of(path: &Path) -> Vec<String> {
        let bytes = std::fs::read(path).unwrap();
        let find = |from: usize, needle: &[u8]| {
            bytes[from..]
                .windows(needle.len())
                .position(|w| w == needle)
                .map(|p| p + from)
        };
        let mut found = Vec::new();
        let mut from = 0;
        while let Some(start) = find(from, b"<?xpacket begin") {
            let end = find(start, b"<?xpacket end=\"w\"?>").unwrap() + 19;
            found.push(String::from_utf8(bytes[start..end].to_vec()).unwrap());
            from = end;
        }
        found
    }

    /// Where the compressed pixels of a file start and end: what must not change.
    fn pixel_bytes(path: &Path) -> Vec<u8> {
        let bytes = std::fs::read(path).unwrap();
        match ArchiveFormat::of(path) {
            ArchiveFormat::Jpeg => {
                let sos = bytes.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
                bytes[sos..].to_vec()
            }
            ArchiveFormat::Png => {
                let mut out = Vec::new();
                let mut at = 8;
                while at + 12 <= bytes.len() {
                    let end = at
                        + 12
                        + u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
                    if &bytes[at + 4..at + 8] == b"IDAT" {
                        out.extend_from_slice(&bytes[at..end]);
                    }
                    at = end;
                }
                out
            }
            ArchiveFormat::Tiff => crate::imaging::open_rgb(path).unwrap().into_raw(),
        }
    }

    #[test]
    fn a_caption_is_the_description_and_the_note_moves_aside() {
        let dir = scratch("exif_caption");
        let stamp = |s: &str| Some(s.to_string());
        for format in ALL {
            let path = filed(&dir, format);
            let before = crate::imaging::open_rgb(&path).unwrap();
            write_provenance(&path, "1978/a.jpg", circa(), Some(CAPTION), &[], None);

            // What libraries show as the description is the caption, line break and umlauts included.
            assert_eq!(
                text(&path, ::exif::Tag::ImageDescription),
                stamp(CAPTION),
                "{format:?}"
            );
            // Where the source and the rough date went.
            assert_eq!(
                raw(&path, DOCUMENT_NAME),
                Some(b"Source: 1978/a.jpg; date: circa 1975".to_vec()),
                "{format:?}"
            );
            // Windows reads these as UTF-16.
            for tag in [XP_COMMENT, XP_SUBJECT] {
                assert_eq!(
                    windows_text(&raw(&path, tag).unwrap()),
                    CAPTION,
                    "{format:?} {tag:#x}"
                );
            }
            // And XMP, as the escaped text of dc:description.
            let xmp = xmp_of(&path);
            assert_eq!(xmp.len(), 1, "{format:?}");
            assert!(
                xmp[0].contains(
                    "<dc:description><rdf:Alt><rdf:li xml:lang=\"x-default\">Oma Rosa &amp; Tante Heidi vor dem Haus in Thun &lt;Konfirmation&gt;\nZweite Zeile: ä ö ü é</rdf:li>"
                ),
                "{format:?}: {}",
                xmp[0]
            );
            // The rest stays: the scanner's tag, the date, the pixels.
            assert_eq!(text(&path, ::exif::Tag::Make), stamp("Epson"), "{format:?}");
            assert_eq!(
                text(&path, ::exif::Tag::DateTimeOriginal),
                stamp("1975:01:01 00:00:00"),
                "{format:?}"
            );
            assert_eq!(text(&path, ::exif::Tag::Software), stamp("Photo Archiver"));
            assert_eq!(
                crate::imaging::open_rgb(&path).unwrap(),
                before,
                "{format:?}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn clearing_a_caption_puts_the_note_back_and_takes_out_what_it_added() {
        let dir = scratch("exif_clear");
        let stamp = |s: &str| Some(s.to_string());
        for format in ALL {
            let path = filed(&dir, format);
            write_provenance(&path, "1978/a.jpg", circa(), Some(CAPTION), &[], None);
            let with = pixel_bytes(&path);
            // A caption of blanks is none.
            write_provenance(&path, "1978/a.jpg", circa(), Some(" \n "), &[], None);

            assert_eq!(
                text(&path, ::exif::Tag::ImageDescription),
                stamp("Source: 1978/a.jpg; date: circa 1975"),
                "{format:?}"
            );
            assert_eq!(raw(&path, XP_COMMENT), None, "{format:?}");
            assert_eq!(raw(&path, XP_SUBJECT), None, "{format:?}");
            assert!(xmp_of(&path).is_empty(), "{format:?}");
            // Nothing of the old caption is left lying in the file, either.
            let bytes = std::fs::read(&path).unwrap();
            assert!(
                !bytes.windows(11).any(|w| w == b"Tante Heidi"),
                "{format:?}"
            );
            assert_eq!(text(&path, ::exif::Tag::Make), stamp("Epson"), "{format:?}");
            assert_eq!(pixel_bytes(&path), with, "{format:?}");

            // Set again, changed, and gone again: always one description, one packet.
            write_provenance(&path, "1978/a.jpg", circa(), Some("Erste"), &[], None);
            write_provenance(&path, "1978/a.jpg", circa(), Some("Zweite ö"), &[], None);
            assert_eq!(
                text(&path, ::exif::Tag::ImageDescription),
                stamp("Zweite ö"),
                "{format:?}"
            );
            assert_eq!(xmp_of(&path).len(), 1, "{format:?}");
            assert!(
                xmp_of(&path)[0].contains(">Zweite ö</rdf:li>"),
                "{format:?}"
            );
            assert_eq!(pixel_bytes(&path), with, "{format:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn changing_a_caption_in_place_leaves_the_pixels_as_they_are() {
        let dir = scratch("exif_inplace");
        for format in ALL {
            let path = filed(&dir, format);
            let pixels = pixel_bytes(&path);
            let decoded = crate::imaging::open_rgb(&path).unwrap();
            for caption in [Some("Oma"), Some(CAPTION), None, Some("Opa")] {
                write_provenance(&path, "1978/a.jpg", circa(), caption, &[], None);
                assert_eq!(pixel_bytes(&path), pixels, "{format:?} {caption:?}");
                assert_eq!(
                    crate::imaging::open_rgb(&path).unwrap(),
                    decoded,
                    "{format:?} {caption:?}"
                );
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The table of IFD0 is in ascending order of tag in the file as it is written.
    #[test]
    fn the_exif_table_stays_in_order_with_the_windows_tags_in_it() {
        let dir = scratch("exif_order");
        for format in ALL {
            let path = filed(&dir, format);
            write_provenance(&path, "1978/a.jpg", circa(), Some(CAPTION), &[], None);
            let mut bytes = std::fs::read(&path).unwrap();
            let tiff: Vec<u8> = match format {
                ArchiveFormat::Tiff => bytes,
                ArchiveFormat::Jpeg => {
                    let at = bytes.windows(6).position(|w| w == b"Exif\0\0").unwrap() + 6;
                    bytes.split_off(at)
                }
                ArchiveFormat::Png => {
                    let at = bytes.windows(4).position(|w| w == b"eXIf").unwrap() + 4;
                    bytes.split_off(at)
                }
            };
            let mut copy = tiff.clone();
            assert!(!sort_ifd0(&mut copy), "{format:?}");
            let at = u32::from_le_bytes(tiff[4..8].try_into().unwrap()) as usize;
            let count = u16::from_le_bytes([tiff[at], tiff[at + 1]]) as usize;
            let tags: Vec<u16> = (0..count)
                .map(|n| u16::from_le_bytes([tiff[at + 2 + n * 12], tiff[at + 3 + n * 12]]))
                .collect();
            assert!(tags.windows(2).all(|w| w[0] < w[1]), "{format:?} {tags:x?}");
            assert!(
                tags.contains(&XP_COMMENT) && tags.contains(&0x8769),
                "{format:?}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn xmp_written_by_another_program_is_left_alone() {
        let dir = scratch("exif_foreign");
        let foreign = "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?><x:xmpmeta xmlns:x=\"adobe:ns:meta/\" x:xmptk=\"Other\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description rdf:about=\"\" xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\" xmp:Rating=\"4\"/></rdf:RDF></x:xmpmeta><?xpacket end=\"w\"?>";
        for format in ALL {
            let path = filed(&dir, format);
            write_provenance(&path, "1978/a.jpg", circa(), None, &[], None);
            match format {
                ArchiveFormat::Jpeg => {
                    let mut jpg = std::fs::read(&path).unwrap();
                    let at = scan_jpeg(&jpg).unwrap().insert_at;
                    let mut segment = vec![0xff, 0xe1];
                    let len = XMP_JPEG_HEADER.len() + foreign.len() + 2;
                    segment.extend_from_slice(&(len as u16).to_be_bytes());
                    segment.extend_from_slice(XMP_JPEG_HEADER);
                    segment.extend_from_slice(foreign.as_bytes());
                    jpg.splice(at..at, segment);
                    std::fs::write(&path, jpg).unwrap();
                }
                ArchiveFormat::Png => {
                    let png = std::fs::read(&path).unwrap();
                    let mut data = XMP_PNG_KEYWORD.to_vec();
                    data.extend_from_slice(&[0, 0, 0, 0]);
                    data.extend_from_slice(foreign.as_bytes());
                    let mut out = png[..33].to_vec();
                    push_png_chunk(&mut out, b"iTXt", &data);
                    out.extend_from_slice(&png[33..]);
                    std::fs::write(&path, out).unwrap();
                }
                ArchiveFormat::Tiff => {
                    let mut md = Metadata::new_from_path(&path).unwrap();
                    md.set_tag(ExifTag::UnknownINT8U(
                        foreign.as_bytes().to_vec(),
                        XMP_TIFF_TAG,
                        little_exif::ifd::ExifTagGroup::GENERIC,
                    ));
                    md.write_to_file(&path).unwrap();
                }
            }
            assert_eq!(xmp_of(&path), [foreign], "{format:?} before");

            // The caption still goes to EXIF; theirs stays, and this app adds no second packet.
            write_provenance(&path, "1978/a.jpg", circa(), Some(CAPTION), &[], None);
            assert_eq!(
                text(&path, ::exif::Tag::ImageDescription),
                Some(CAPTION.to_string()),
                "{format:?}"
            );
            assert_eq!(xmp_of(&path), [foreign], "{format:?} with a caption");
            write_provenance(&path, "1978/a.jpg", circa(), None, &[], None);
            assert_eq!(xmp_of(&path), [foreign], "{format:?} cleared");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn windows_tags_of_a_scan_stay_unless_this_app_wrote_them() {
        let dir = scratch("exif_windows");
        let path = filed(&dir, ArchiveFormat::Jpeg);
        let mut md = Metadata::new_from_path(&path).unwrap();
        md.set_tag(ExifTag::UnknownINT8U(
            utf16le("Kommentar von Hand"),
            XP_COMMENT,
            little_exif::ifd::ExifTagGroup::GENERIC,
        ));
        md.write_to_file(&path).unwrap();
        // A file this app has not written: no caption, nothing taken away.
        write_provenance(&path, "a.jpg", circa(), None, &[], None);
        assert_eq!(
            windows_text(&raw(&path, XP_COMMENT).unwrap()),
            "Kommentar von Hand"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn people_go_where_photo_libraries_read_them_and_come_out_again() {
        let dir = scratch("exif_people");
        let stamp = |s: &str| Some(s.to_string());
        let who = names(&["Rosa Bühler", "Hans & Co <Maler>", "Anna/Marie", "Zoë 😀"]);
        for format in ALL {
            let path = filed(&dir, format);
            let bare = pixel_bytes(&path);
            write_provenance(&path, "1978/a.jpg", circa(), Some(CAPTION), &who, None);

            // Windows shows these as the tags, `;` between them.
            assert_eq!(
                windows_text(&raw(&path, XP_KEYWORDS).unwrap()),
                "Rosa Bühler;Hans & Co <Maler>;Anna/Marie;Zoë 😀",
                "{format:?}"
            );
            let xmp = xmp_of(&path);
            assert_eq!(xmp.len(), 1, "{format:?}");
            let items = |tag: &str| {
                let start = xmp[0]
                    .find(&format!("<{tag}>"))
                    .unwrap_or_else(|| panic!("{tag}"));
                let end = xmp[0].find(&format!("</{tag}>")).unwrap();
                xmp[0][start..end]
                    .split("<rdf:li>")
                    .skip(1)
                    .map(|i| i.split("</rdf:li>").next().unwrap().to_string())
                    .collect::<Vec<_>>()
            };
            let escaped = [
                "Rosa Bühler",
                "Hans &amp; Co &lt;Maler&gt;",
                "Anna/Marie",
                "Zoë 😀",
            ];
            assert_eq!(items("dc:subject"), escaped, "{format:?}");
            assert_eq!(items("Iptc4xmpExt:PersonInImage"), escaped, "{format:?}");
            // A tag list is a path: a slash in a name is not one there.
            assert_eq!(
                items("digiKam:TagsList"),
                [
                    "Rosa Bühler",
                    "Hans &amp; Co &lt;Maler&gt;",
                    "Anna\u{2215}Marie",
                    "Zoë 😀"
                ],
                "{format:?}"
            );
            assert!(xmp[0]
                .contains("xmlns:Iptc4xmpExt=\"http://iptc.org/std/Iptc4xmpExt/2008-02-29/\""));
            assert!(xmp[0].contains("xmlns:digiKam=\"http://www.digikam.org/ns/1.0/\""));
            // The caption, the note and the scanner's tag are all still there.
            assert!(xmp[0].contains("<dc:description>"), "{format:?}");
            assert_eq!(
                text(&path, ::exif::Tag::ImageDescription),
                stamp(CAPTION),
                "{format:?}"
            );
            assert_eq!(
                raw(&path, DOCUMENT_NAME),
                Some(b"Source: 1978/a.jpg; date: circa 1975".to_vec()),
                "{format:?}"
            );
            assert_eq!(text(&path, ::exif::Tag::Make), stamp("Epson"), "{format:?}");
            assert_eq!(pixel_bytes(&path), bare, "{format:?}");

            // One name less: the file says so, and the caption stays.
            write_provenance(&path, "1978/a.jpg", circa(), Some(CAPTION), &who[..1], None);
            assert_eq!(
                windows_text(&raw(&path, XP_KEYWORDS).unwrap()),
                "Rosa Bühler",
                "{format:?}"
            );
            assert_eq!(xmp_of(&path).len(), 1, "{format:?}");
            assert!(!xmp_of(&path)[0].contains("Maler"), "{format:?}");
            assert!(xmp_of(&path)[0].contains("<dc:description>"), "{format:?}");

            // People without a caption: a packet of their own, the note as the description.
            write_provenance(&path, "1978/a.jpg", circa(), None, &who[..2], None);
            assert!(!xmp_of(&path)[0].contains("<dc:description>"), "{format:?}");
            assert!(xmp_of(&path)[0].contains("Maler"), "{format:?}");
            assert_eq!(
                text(&path, ::exif::Tag::ImageDescription),
                stamp("Source: 1978/a.jpg; date: circa 1975"),
                "{format:?}"
            );

            // None left: nothing of them is in the file.
            write_provenance(&path, "1978/a.jpg", circa(), Some(CAPTION), &[], None);
            assert_eq!(raw(&path, XP_KEYWORDS), None, "{format:?}");
            assert_eq!(xmp_of(&path).len(), 1, "{format:?}");
            for gone in ["subject", "PersonInImage", "TagsList"] {
                assert!(!xmp_of(&path)[0].contains(gone), "{format:?} {gone}");
            }
            write_provenance(&path, "1978/a.jpg", circa(), None, &[], None);
            assert!(xmp_of(&path).is_empty(), "{format:?}");
            let bytes = std::fs::read(&path).unwrap();
            assert!(!bytes.windows(5).any(|w| w == b"Maler"), "{format:?}");
            assert!(
                !bytes.windows(6).any(|w| w == "Bühler".as_bytes()),
                "{format:?}"
            );
            assert_eq!(pixel_bytes(&path), bare, "{format:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_full_house_of_people_and_caption_fits_in_one_xmp_segment() {
        let dir = scratch("exif_people_full");
        let who: Vec<String> = (0..crate::people::MAX_PER_PHOTO)
            .map(|n| format!("{n:02}{}", "&".repeat(crate::people::MAX_NAME - 2)))
            .collect();
        let caption = "&".repeat(crate::db::MAX_CAPTION);
        let path = filed(&dir, ArchiveFormat::Jpeg);
        let part = "&".repeat(80);
        let place = Place {
            name: "&".repeat(crate::places::MAX_NAME),
            lat: Some(46.0),
            lon: Some(7.0),
            city: Some(part.clone()),
            state: Some(part.clone()),
            country: Some(part),
        };
        write_provenance(
            &path,
            "1978/a.jpg",
            circa(),
            Some(&caption),
            &who,
            Some(&place),
        );
        assert_eq!(xmp_of(&path).len(), 1);
        assert!(xmp_of(&path)[0].len() < 0xffff - 40);
        assert!(xmp_of(&path)[0].contains("Iptc4xmpCore:Location"));
        assert_eq!(
            windows_text(&raw(&path, XP_KEYWORDS).unwrap())
                .split(';')
                .count(),
            who.len()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn people_do_not_touch_xmp_or_keywords_somebody_else_wrote() {
        let dir = scratch("exif_people_foreign");
        let foreign = "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?><x:xmpmeta xmlns:x=\"adobe:ns:meta/\" x:xmptk=\"Other\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description rdf:about=\"\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\"><dc:subject><rdf:Bag><rdf:li>Urlaub</rdf:li></rdf:Bag></dc:subject></rdf:Description></rdf:RDF></x:xmpmeta><?xpacket end=\"w\"?>";
        let path = filed(&dir, ArchiveFormat::Jpeg);
        let mut jpg = std::fs::read(&path).unwrap();
        let at = scan_jpeg(&jpg).unwrap().insert_at;
        let mut segment = vec![0xff, 0xe1];
        let len = XMP_JPEG_HEADER.len() + foreign.len() + 2;
        segment.extend_from_slice(&(len as u16).to_be_bytes());
        segment.extend_from_slice(XMP_JPEG_HEADER);
        segment.extend_from_slice(foreign.as_bytes());
        jpg.splice(at..at, segment);
        std::fs::write(&path, jpg).unwrap();

        write_provenance(&path, "1978/a.jpg", circa(), None, &names(&["Rosa"]), None);
        assert_eq!(xmp_of(&path), [foreign]);
        write_provenance(&path, "1978/a.jpg", circa(), None, &[], None);
        assert_eq!(xmp_of(&path), [foreign]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn at(name: &str, lat: f64, lon: f64) -> Place {
        Place {
            name: name.into(),
            lat: Some(lat),
            lon: Some(lon),
            ..Default::default()
        }
    }

    /// Read the exif of a file the way the other programs would.
    fn read_exif(path: &Path) -> ::exif::Exif {
        let mut reader = std::io::BufReader::new(std::fs::File::open(path).unwrap());
        ::exif::Reader::new()
            .read_from_container(&mut reader)
            .unwrap()
    }

    /// Where the GPS entries of a file say it was taken, as signed degrees.
    fn gps(path: &Path) -> Option<(f64, f64)> {
        let exif = read_exif(path);
        let axis = |value: ::exif::Tag, reference: ::exif::Tag, negative: &str| {
            let ::exif::Value::Rational(v) = &exif.get_field(value, ::exif::In::PRIMARY)?.value
            else {
                return None;
            };
            assert_eq!(v.len(), 3);
            let degrees = v[0].to_f64() + v[1].to_f64() / 60.0 + v[2].to_f64() / 3600.0;
            let ::exif::Value::Ascii(r) = &exif.get_field(reference, ::exif::In::PRIMARY)?.value
            else {
                return None;
            };
            Some(if r[0] == negative.as_bytes() {
                -degrees
            } else {
                degrees
            })
        };
        Some((
            axis(::exif::Tag::GPSLatitude, ::exif::Tag::GPSLatitudeRef, "S")?,
            axis(::exif::Tag::GPSLongitude, ::exif::Tag::GPSLongitudeRef, "W")?,
        ))
    }

    fn has(path: &Path, tag: ::exif::Tag) -> bool {
        read_exif(path)
            .get_field(tag, ::exif::In::PRIMARY)
            .is_some()
    }

    /// The tags of IFD0 of a file, whose pointer to the GPS directory is among them
    /// when there is one.
    fn ifd0_tags(path: &Path) -> Vec<u16> {
        let mut bytes = std::fs::read(path).unwrap();
        let tiff: Vec<u8> = match ArchiveFormat::of(path) {
            ArchiveFormat::Tiff => bytes,
            ArchiveFormat::Jpeg => {
                let at = bytes.windows(6).position(|w| w == b"Exif\0\0").unwrap() + 6;
                bytes.split_off(at)
            }
            ArchiveFormat::Png => {
                let at = bytes.windows(4).position(|w| w == b"eXIf").unwrap() + 4;
                bytes.split_off(at)
            }
        };
        let at = u32::from_le_bytes(tiff[4..8].try_into().unwrap()) as usize;
        let count = u16::from_le_bytes([tiff[at], tiff[at + 1]]) as usize;
        (0..count)
            .map(|n| u16::from_le_bytes([tiff[at + 2 + n * 12], tiff[at + 3 + n * 12]]))
            .collect()
    }

    const GPS_INFO: u16 = 0x8825;

    fn near(got: Option<(f64, f64)>, want: (f64, f64), what: &str) {
        let (lat, lon) = got.unwrap_or_else(|| panic!("no position: {what}"));
        assert!(
            (lat - want.0).abs() < 1e-6 && (lon - want.1).abs() < 1e-6,
            "{what}: {lat}, {lon} is not {want:?}"
        );
    }

    #[test]
    fn a_place_goes_into_gps_and_xmp_of_every_format_and_comes_out_again() {
        let dir = scratch("exif_place");
        let stamp = |s: &str| Some(s.to_string());
        let cases = [
            ("Bern", 46.948, 7.4474, "N", "E"),
            ("Sydney", -33.8688, 151.2093, "S", "E"),
            ("New York", 40.7128, -74.006, "N", "W"),
            ("Buenos Aires", -34.6037, -58.3816, "S", "W"),
            ("Null Island", 0.0, 0.0, "N", "E"),
            ("Fidschi", -17.713371, 179.999999, "S", "E"),
            ("Alert", 82.5018, -62.3481, "N", "W"),
            ("Pol", -90.0, -180.0, "S", "W"),
        ];
        for format in ALL {
            let path = filed(&dir, format);
            let bare = pixel_bytes(&path);
            for (name, lat, lon, lat_ref, lon_ref) in cases {
                let place = Place {
                    city: Some(name.into()),
                    state: Some("Kanton <Bern>".into()),
                    country: Some("Land & Leute".into()),
                    ..at(name, lat, lon)
                };
                let what = format!("{format:?} {name}");
                write_provenance(
                    &path,
                    "1978/a.jpg",
                    circa(),
                    Some(CAPTION),
                    &[],
                    Some(&place),
                );
                near(gps(&path), (lat, lon), &what);
                assert_eq!(
                    text(&path, ::exif::Tag::GPSLatitudeRef),
                    stamp(lat_ref),
                    "{what}"
                );
                assert_eq!(
                    text(&path, ::exif::Tag::GPSLongitudeRef),
                    stamp(lon_ref),
                    "{what}"
                );
                assert_eq!(
                    text(&path, ::exif::Tag::GPSMapDatum),
                    stamp("WGS-84"),
                    "{what}"
                );
                let version = match read_exif(&path)
                    .get_field(::exif::Tag::GPSVersionID, ::exif::In::PRIMARY)
                    .map(|f| &f.value)
                {
                    Some(::exif::Value::Byte(v)) => v.clone(),
                    other => panic!("{what}: {other:?}"),
                };
                assert_eq!(version, [2, 3, 0, 0], "{what}");
                assert!(ifd0_tags(&path).contains(&GPS_INFO), "{what}");

                let xmp = xmp_of(&path);
                assert_eq!(xmp.len(), 1, "{what}");
                for expected in [
                    format!("<photoshop:City>{name}</photoshop:City>"),
                    "<photoshop:State>Kanton &lt;Bern&gt;</photoshop:State>".to_string(),
                    "<photoshop:Country>Land &amp; Leute</photoshop:Country>".to_string(),
                    format!("<Iptc4xmpCore:Location>{name}</Iptc4xmpCore:Location>"),
                    "xmlns:photoshop=\"http://ns.adobe.com/photoshop/1.0/\"".to_string(),
                    "xmlns:Iptc4xmpCore=\"http://iptc.org/std/Iptc4xmpCore/1.0/xmlns/\""
                        .to_string(),
                    "<dc:description>".to_string(),
                ] {
                    assert!(xmp[0].contains(&expected), "{what}: {expected}");
                }
                assert_eq!(text(&path, ::exif::Tag::Make), stamp("Epson"), "{what}");
                assert_eq!(
                    text(&path, ::exif::Tag::ImageDescription),
                    stamp(CAPTION),
                    "{what}"
                );
                assert_eq!(pixel_bytes(&path), bare, "{what} pixels");
            }

            // A name without a position: where it was is in the XMP, and no GPS is left.
            let home = Place {
                name: "Müller & Söhne <Haus>".into(),
                ..Default::default()
            };
            write_provenance(&path, "1978/a.jpg", circa(), None, &[], Some(&home));
            assert_eq!(gps(&path), None, "{format:?} name only");
            assert!(!has(&path, ::exif::Tag::GPSVersionID), "{format:?}");
            assert!(
                !ifd0_tags(&path).contains(&GPS_INFO),
                "{format:?} no empty GPS directory"
            );
            let xmp = xmp_of(&path);
            assert_eq!(xmp.len(), 1, "{format:?}");
            assert!(
                xmp[0].contains(
                    "<Iptc4xmpCore:Location>Müller &amp; Söhne &lt;Haus&gt;</Iptc4xmpCore:Location>"
                ),
                "{format:?}"
            );
            for gone in ["City", "State", "Country", "description"] {
                assert!(!xmp[0].contains(gone), "{format:?} {gone}");
            }

            // Back with a position, then none: nothing of the place is left in the file.
            write_provenance(
                &path,
                "1978/a.jpg",
                circa(),
                None,
                &[],
                Some(&at("Bern", 46.9, 7.4)),
            );
            near(gps(&path), (46.9, 7.4), &format!("{format:?} again"));
            write_provenance(&path, "1978/a.jpg", circa(), None, &[], None);
            assert_eq!(gps(&path), None, "{format:?} cleared");
            assert!(!ifd0_tags(&path).contains(&GPS_INFO), "{format:?} cleared");
            assert!(xmp_of(&path).is_empty(), "{format:?} cleared");
            let bytes = std::fs::read(&path).unwrap();
            for gone in [
                &b"Iptc4xmpCore"[..],
                b"photoshop",
                "Söhne".as_bytes(),
                b"WGS-84",
            ] {
                assert!(
                    !bytes.windows(gone.len()).any(|w| w == gone),
                    "{format:?} {}",
                    String::from_utf8_lossy(gone)
                );
            }
            assert_eq!(text(&path, ::exif::Tag::Make), stamp("Epson"), "{format:?}");
            assert_eq!(
                text(&path, ::exif::Tag::ImageDescription),
                stamp("Source: 1978/a.jpg; date: circa 1975"),
                "{format:?}"
            );
            assert_eq!(pixel_bytes(&path), bare, "{format:?} pixels at the end");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn writing_the_same_place_again_changes_nothing() {
        let dir = scratch("exif_place_twice");
        let place = Place {
            city: Some("Bern".into()),
            country: Some("Schweiz".into()),
            ..at("Bern", 46.948, 7.4474)
        };
        for format in ALL {
            let path = filed(&dir, format);
            write_provenance(
                &path,
                "1978/a.jpg",
                circa(),
                Some(CAPTION),
                &[],
                Some(&place),
            );
            let once = std::fs::read(&path).unwrap();
            write_provenance(
                &path,
                "1978/a.jpg",
                circa(),
                Some(CAPTION),
                &[],
                Some(&place),
            );
            assert_eq!(std::fs::read(&path).unwrap(), once, "{format:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_gps_of_a_scan_is_kept_until_a_position_replaces_it() {
        use little_exif::rational::uR64;
        let dir = scratch("exif_place_scan");
        let stamp = |s: &str| Some(s.to_string());
        for format in ALL {
            let path = filed(&dir, format);
            let mut md = Metadata::new_from_path(&path).unwrap();
            md.set_tag(ExifTag::GPSVersionID(vec![2, 2, 0, 0]));
            md.set_tag(ExifTag::GPSLatitudeRef("N".into()));
            md.set_tag(ExifTag::GPSLatitude(degrees_minutes_seconds(47.5)));
            md.set_tag(ExifTag::GPSLongitudeRef("E".into()));
            md.set_tag(ExifTag::GPSLongitude(degrees_minutes_seconds(9.25)));
            md.set_tag(ExifTag::GPSAltitudeRef(vec![0]));
            md.set_tag(ExifTag::GPSAltitude(vec![uR64 {
                nominator: 1200,
                denominator: 1,
            }]));
            md.write_to_file(&path).unwrap();
            let what = format!("{format:?}");

            // Filed with no place: the scan's position stays, however often it is written.
            for _ in 0..2 {
                write_provenance(&path, "1978/a.jpg", circa(), None, &[], None);
                near(gps(&path), (47.5, 9.25), &what);
                assert!(has(&path, ::exif::Tag::GPSAltitude), "{what}");
            }
            // A place without a position does not touch it either.
            write_provenance(
                &path,
                "1978/a.jpg",
                circa(),
                None,
                &[],
                Some(&at_name("Thun")),
            );
            near(gps(&path), (47.5, 9.25), &what);
            assert!(
                xmp_of(&path)[0].contains("<Iptc4xmpCore:Location>Thun<"),
                "{what}"
            );

            // A position is the photo's one: the scan's is replaced, with its altitude.
            write_provenance(
                &path,
                "1978/a.jpg",
                circa(),
                None,
                &[],
                Some(&at("Thun", 46.758, 7.628)),
            );
            near(gps(&path), (46.758, 7.628), &what);
            assert!(!has(&path, ::exif::Tag::GPSAltitude), "{what}");
            assert!(!has(&path, ::exif::Tag::GPSAltitudeRef), "{what}");
            // A place without a position afterwards takes this app's own out.
            write_provenance(
                &path,
                "1978/a.jpg",
                circa(),
                None,
                &[],
                Some(&at_name("Thun")),
            );
            assert_eq!(gps(&path), None, "{what}");
            assert_eq!(text(&path, ::exif::Tag::Make), stamp("Epson"), "{what}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn at_name(name: &str) -> Place {
        Place {
            name: name.into(),
            ..Default::default()
        }
    }

    fn add_foreign_xmp(path: &Path, foreign: &str) {
        match ArchiveFormat::of(path) {
            ArchiveFormat::Jpeg => {
                let mut jpg = std::fs::read(path).unwrap();
                let at = scan_jpeg(&jpg).unwrap().insert_at;
                let mut segment = vec![0xff, 0xe1];
                let len = XMP_JPEG_HEADER.len() + foreign.len() + 2;
                segment.extend_from_slice(&(len as u16).to_be_bytes());
                segment.extend_from_slice(XMP_JPEG_HEADER);
                segment.extend_from_slice(foreign.as_bytes());
                jpg.splice(at..at, segment);
                std::fs::write(path, jpg).unwrap();
            }
            ArchiveFormat::Png => {
                let png = std::fs::read(path).unwrap();
                let mut data = XMP_PNG_KEYWORD.to_vec();
                data.extend_from_slice(&[0, 0, 0, 0]);
                data.extend_from_slice(foreign.as_bytes());
                let mut out = png[..33].to_vec();
                push_png_chunk(&mut out, b"iTXt", &data);
                out.extend_from_slice(&png[33..]);
                std::fs::write(path, out).unwrap();
            }
            ArchiveFormat::Tiff => {
                let mut md = Metadata::new_from_path(path).unwrap();
                md.set_tag(ExifTag::UnknownINT8U(
                    foreign.as_bytes().to_vec(),
                    XMP_TIFF_TAG,
                    little_exif::ifd::ExifTagGroup::GENERIC,
                ));
                md.write_to_file(path).unwrap();
            }
        }
    }

    #[test]
    fn a_place_leaves_xmp_from_another_program_alone_and_goes_to_exif() {
        let dir = scratch("exif_place_foreign");
        let foreign = "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?><x:xmpmeta xmlns:x=\"adobe:ns:meta/\" x:xmptk=\"Other\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description rdf:about=\"\" xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\" xmp:Rating=\"4\"/></rdf:RDF></x:xmpmeta><?xpacket end=\"w\"?>";
        for format in ALL {
            let path = filed(&dir, format);
            write_provenance(&path, "1978/a.jpg", circa(), None, &[], None);
            add_foreign_xmp(&path, foreign);
            assert_eq!(xmp_of(&path), [foreign], "{format:?} before");

            let place = Place {
                city: Some("Bern".into()),
                ..at("Bern", 46.948, 7.4474)
            };
            write_provenance(&path, "1978/a.jpg", circa(), None, &[], Some(&place));
            near(gps(&path), (46.948, 7.4474), &format!("{format:?}"));
            assert_eq!(xmp_of(&path), [foreign], "{format:?} with a place");
            write_provenance(&path, "1978/a.jpg", circa(), None, &[], None);
            assert_eq!(gps(&path), None, "{format:?} cleared");
            assert_eq!(xmp_of(&path), [foreign], "{format:?} cleared");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_coordinate_is_exact_to_a_millionth_of_a_degree() {
        let value = |v: f64| -> f64 {
            let parts = degrees_minutes_seconds(v);
            f64::from(parts[0].clone())
                + f64::from(parts[1].clone()) / 60.0
                + f64::from(parts[2].clone()) / 3600.0
        };
        for v in [
            0.0, 46.6242, 8.041389, 179.999999, 0.000001, 12.5, 89.999999, 7.0,
        ] {
            assert!((value(v) - v).abs() < 1e-9, "{v}");
            assert!((value(-v) - v).abs() < 1e-9, "-{v}");
        }
        let parts = degrees_minutes_seconds(46.6242);
        assert_eq!(
            (parts[0].nominator, parts[1].nominator, parts[2].nominator),
            (46, 37, 27_120_000)
        );
    }

    #[test]
    fn xmp_text_is_escaped() {
        let packet = String::from_utf8(xmp_packet(
            Some("a & b < c > \"d\" 'e'\u{0}\u{7}\u{ffff}\tf"),
            &[],
            None,
            None,
        ))
        .unwrap();
        assert!(
            packet.contains(">a &amp; b &lt; c &gt; \"d\" 'e'\tf</rdf:li>"),
            "{packet}"
        );
        assert!(is_ours(packet.as_bytes()));
        assert!(!is_ours(b"<x:xmpmeta x:xmptk=\"Adobe XMP Core\">"));
    }

    #[test]
    fn only_a_description_somebody_wrote_is_taken_as_a_caption() {
        let read = |s: &str| real_description(s.as_bytes());
        for text in [
            "Oma Rosa und Tante Heidi in Thun",
            "Hochzeit 1978",
            "Strand von Rimini\nSommer",
        ] {
            assert_eq!(read(text).as_deref(), Some(text), "{text}");
        }
        assert_eq!(
            read("  Ferien in Thun \0\0").as_deref(),
            Some("Ferien in Thun")
        );
        // Latin-1 from an older scanner.
        assert_eq!(
            real_description(b"Z\xfcrich im Winter").as_deref(),
            Some("Zürich im Winter")
        );
        for text in [
            "",
            "   ",
            "\0\0\0\0",
            "Oma",
            "OLYMPUS DIGITAL CAMERA",
            "EPSON Scan",
            "SONY DSC",
            "Created with GIMP",
            "IMG_0042.jpg",
            "1234 5678",
            "Source: 1978/a.jpg; date: circa 1975",
            "KODAK EASYSHARE",
        ] {
            assert_eq!(read(text), None, "{text:?}");
        }
    }

    #[test]
    fn a_scan_that_describes_itself_is_read_as_a_caption() {
        let dir = scratch("exif_read");
        let path = dir.join("scan.jpg");
        crate::imaging::save_rgb(&photo(), &path).unwrap();
        assert_eq!(read_caption(&path), None);
        let mut md = Metadata::new();
        md.set_tag(ExifTag::ImageDescription(
            "Grosi mit Heidi in Thun".to_string(),
        ));
        md.write_to_file(&path).unwrap();
        assert_eq!(
            read_caption(&path).as_deref(),
            Some("Grosi mit Heidi in Thun")
        );
        md.set_tag(ExifTag::ImageDescription(
            "OLYMPUS DIGITAL CAMERA".to_string(),
        ));
        md.write_to_file(&path).unwrap();
        assert_eq!(read_caption(&path), None);
        // Only JPEGs are looked into.
        let tif = dir.join("scan.tif");
        crate::imaging::save_rgb(&photo(), &tif).unwrap();
        assert_eq!(read_caption(&tif), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    fn regions() -> FaceRegions {
        FaceRegions {
            width: 70,
            height: 50,
            faces: vec![
                FaceRegion {
                    name: "Rosa Bühler".to_string(),
                    x: 0.125,
                    y: 0.25,
                    w: 0.25,
                    h: 0.5,
                },
                FaceRegion {
                    name: "O\"Neil <&> 'x'".to_string(),
                    x: 0.625,
                    y: 0.125,
                    w: 0.125,
                    h: 0.25,
                },
            ],
        }
    }

    fn close(a: &FaceRegions, b: &FaceRegions) -> bool {
        let near = |p: f32, q: f32| (p - q).abs() < 1e-4;
        (a.width, a.height) == (b.width, b.height)
            && a.faces.len() == b.faces.len()
            && a.faces.iter().zip(&b.faces).all(|(f, g)| {
                f.name == g.name
                    && near(f.x, g.x)
                    && near(f.y, g.y)
                    && near(f.w, g.w)
                    && near(f.h, g.h)
            })
    }

    fn who() -> Vec<String> {
        names(&["Rosa Bühler", "O\"Neil <&> 'x'"])
    }

    #[test]
    fn named_faces_are_written_as_mwg_regions_in_every_format_and_the_pixels_stay() {
        for format in ALL {
            let dir = scratch("exif_regions");
            let path = filed(&dir, format);
            let bare = pixel_bytes(&path);
            write_provenance_with(
                &path,
                "1978/a.jpg",
                circa(),
                Some("Haus"),
                &who(),
                None,
                Some(&regions()),
            );
            assert_eq!(pixel_bytes(&path), bare, "{format:?}");
            assert_eq!(xmp_of(&path).len(), 1, "{format:?}");
            let got = read_face_regions(&path).unwrap();
            assert!(close(&got, &regions()), "{format:?}: {got:?}");
            // The people and the caption are where they were.
            let packet = &xmp_of(&path)[0];
            assert!(packet.contains("<rdf:li>Rosa Bühler</rdf:li>"), "{packet}");
            assert!(packet.contains(">Haus</rdf:li>"), "{packet}");
            // The same photo with the regions only changed: written again in place.
            let mut moved = regions();
            moved.faces.truncate(1);
            moved.faces[0].x = 0.5;
            write_provenance_with(
                &path,
                "1978/a.jpg",
                circa(),
                Some("Haus"),
                &who(),
                None,
                Some(&moved),
            );
            assert_eq!(pixel_bytes(&path), bare, "{format:?}");
            assert!(
                close(&read_face_regions(&path).unwrap(), &moved),
                "{format:?}"
            );
            assert_eq!(xmp_of(&path).len(), 1, "{format:?}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// What exiftool, which reads MWG regions the way photo libraries do, makes of a
    /// file. Nothing when it is not installed.
    fn exiftool_regions(path: &Path) -> Option<serde_json::Value> {
        let out = std::process::Command::new("exiftool")
            .args(["-json", "-struct", "-RegionInfo"])
            .arg(path)
            .output()
            .ok()?;
        let mut json: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
        Some(json[0]["RegionInfo"].take())
    }

    #[test]
    fn exiftool_reads_the_regions_the_way_photo_libraries_do() {
        let mut checked = 0;
        for format in ALL {
            let dir = scratch("exif_regions_exiftool");
            let path = filed(&dir, format);
            write_provenance_with(
                &path,
                "1978/a.jpg",
                circa(),
                None,
                &who(),
                None,
                Some(&regions()),
            );
            if let Some(info) = exiftool_regions(&path) {
                checked += 1;
                let number = |v: &serde_json::Value| {
                    v.as_f64()
                        .or_else(|| v.as_str().and_then(|t| t.parse().ok()))
                        .unwrap()
                };
                assert_eq!(
                    number(&info["AppliedToDimensions"]["W"]),
                    70.0,
                    "{format:?}"
                );
                assert_eq!(
                    number(&info["AppliedToDimensions"]["H"]),
                    50.0,
                    "{format:?}"
                );
                assert_eq!(info["AppliedToDimensions"]["Unit"], "pixel", "{format:?}");
                let list = info["RegionList"].as_array().unwrap();
                assert_eq!(list.len(), 2, "{format:?}");
                let [rosa, neil] = [&list[0], &list[1]];
                assert_eq!(rosa["Name"], "Rosa Bühler");
                assert_eq!(neil["Name"], "O\"Neil <&> 'x'");
                assert_eq!(rosa["Type"], "Face");
                let area = |r: &serde_json::Value, k: &str| number(&r["Area"][k]);
                // The middle of the box and its size, from the top left corner.
                assert!((area(rosa, "X") - 0.25).abs() < 1e-4, "{format:?}");
                assert!((area(rosa, "Y") - 0.5).abs() < 1e-4);
                assert!((area(rosa, "W") - 0.25).abs() < 1e-4);
                assert!((area(rosa, "H") - 0.5).abs() < 1e-4);
                assert_eq!(rosa["Area"]["Unit"], "normalized");
                assert!((area(neil, "X") - 0.6875).abs() < 1e-4);
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
        eprintln!("regions checked with exiftool in {checked} of 3 formats");
    }

    #[test]
    fn regions_are_replaced_on_every_write_and_gone_without_them() {
        for format in ALL {
            let dir = scratch("exif_regions_gone");
            let path = filed(&dir, format);
            write_provenance_with(
                &path,
                "1978/a.jpg",
                circa(),
                None,
                &who(),
                None,
                Some(&regions()),
            );
            assert!(read_face_regions(&path).is_some());
            // A photo that was turned or cropped is written without them.
            write_provenance(&path, "1978/a.jpg", circa(), None, &who(), None);
            assert_eq!(read_face_regions(&path), None, "{format:?}");
            assert!(xmp_of(&path)[0].contains("<rdf:li>Rosa Bühler</rdf:li>"));
            assert!(!xmp_of(&path)[0].contains("mwg-rs"));
            // No faces to write is no regions, not an empty list.
            let none = FaceRegions {
                faces: Vec::new(),
                ..regions()
            };
            write_provenance_with(
                &path,
                "1978/a.jpg",
                circa(),
                None,
                &who(),
                None,
                Some(&none),
            );
            assert!(!xmp_of(&path)[0].contains("mwg-rs"), "{format:?}");
            // Even a photo with no people and no caption has no packet left.
            write_provenance_with(
                &path,
                "1978/a.jpg",
                circa(),
                None,
                &[],
                None,
                Some(&regions()),
            );
            assert!(read_face_regions(&path).is_some());
            write_provenance(&path, "1978/a.jpg", circa(), None, &[], None);
            assert!(xmp_of(&path).is_empty(), "{format:?}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn regions_are_only_written_for_the_picture_they_are_fractions_of() {
        let dir = scratch("exif_regions_size");
        let path = filed(&dir, ArchiveFormat::Jpeg);
        let wrong = FaceRegions {
            width: 50,
            height: 70,
            ..regions()
        };
        write_provenance_with(&path, "a.jpg", circa(), None, &who(), None, Some(&wrong));
        assert_eq!(read_face_regions(&path), None);

        // A picture that is turned by its EXIF is shown the other way round.
        let mut md = Metadata::new_from_path(&path).unwrap();
        md.set_tag(ExifTag::Orientation(vec![6]));
        md.write_to_file(&path).unwrap();
        write_provenance_with(
            &path,
            "a.jpg",
            circa(),
            None,
            &who(),
            None,
            Some(&regions()),
        );
        assert_eq!(read_face_regions(&path), None);
        write_provenance_with(&path, "a.jpg", circa(), None, &who(), None, Some(&wrong));
        assert!(close(&read_face_regions(&path).unwrap(), &wrong));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn regions_are_left_out_rather_than_the_packet_not_fitting() {
        let dir = scratch("exif_regions_full");
        let who: Vec<String> = (0..crate::people::MAX_PER_PHOTO)
            .map(|n| format!("{n:02}{}", "&".repeat(crate::people::MAX_NAME - 2)))
            .collect();
        let caption = "&".repeat(crate::db::MAX_CAPTION);
        let many = FaceRegions {
            faces: who
                .iter()
                .map(|name| FaceRegion {
                    name: name.clone(),
                    x: 0.1,
                    y: 0.1,
                    w: 0.1,
                    h: 0.1,
                })
                .collect(),
            ..regions()
        };
        let path = filed(&dir, ArchiveFormat::Jpeg);
        write_provenance_with(
            &path,
            "a.jpg",
            circa(),
            Some(&caption),
            &who,
            None,
            Some(&many),
        );
        assert_eq!(xmp_of(&path).len(), 1);
        assert_eq!(read_face_regions(&path), None);
        assert!(xmp_of(&path)[0].contains("digiKam:TagsList"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_place_and_named_faces_share_one_file_and_clearing_either_leaves_the_other() {
        for format in ALL {
            let dir = scratch("exif_place_and_regions");
            let path = filed(&dir, format);
            let bare = pixel_bytes(&path);
            let chalet = Place {
                city: Some("Interlaken".into()),
                state: Some("Bern".into()),
                country: Some("Schweiz".into()),
                ..at("Chalet Meier", 46.6863, 7.8632)
            };
            let in_the_file = |what: &str| {
                near(gps(&path), (46.6863, 7.8632), what);
                assert!(ifd0_tags(&path).contains(&GPS_INFO), "{what}");
                let xmp = xmp_of(&path);
                assert_eq!(xmp.len(), 1, "{what}");
                for expected in [
                    "<Iptc4xmpCore:Location>Chalet Meier</Iptc4xmpCore:Location>",
                    "<photoshop:City>Interlaken</photoshop:City>",
                    "<photoshop:Country>Schweiz</photoshop:Country>",
                ] {
                    assert!(xmp[0].contains(expected), "{what}: {expected}");
                }
            };

            write_provenance_with(
                &path,
                "1978/a.jpg",
                circa(),
                Some("Haus"),
                &who(),
                Some(&chalet),
                Some(&regions()),
            );
            let what = format!("{format:?}");
            in_the_file(&what);
            let got = read_face_regions(&path).unwrap();
            assert!(close(&got, &regions()), "{what}: {got:?}");
            let packet = &xmp_of(&path)[0];
            assert!(packet.contains("<rdf:li>Rosa Bühler</rdf:li>"), "{what}");
            assert!(packet.contains(">Haus</rdf:li>"), "{what}");
            assert_eq!(pixel_bytes(&path), bare, "{what} pixels");
            // What exiftool, which photo libraries follow, makes of the same file.
            if let Some(info) = exiftool_regions(&path) {
                assert_eq!(info["RegionList"].as_array().unwrap().len(), 2, "{what}");
            }
            let seen = std::process::Command::new("exiftool")
                .args(["-json", "-n", "-GPSLatitude", "-GPSLongitude", "-City"])
                .arg(&path)
                .output()
                .ok()
                .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok());
            if let Some(seen) = seen {
                let number = |k: &str| seen[0][k].as_f64().unwrap();
                assert!((number("GPSLatitude") - 46.6863).abs() < 1e-5, "{what}");
                assert!((number("GPSLongitude") - 7.8632).abs() < 1e-5, "{what}");
                assert_eq!(seen[0]["City"], "Interlaken", "{what}");
            }

            // The faces go (a crop moved them): the place and its GPS stay.
            write_provenance(
                &path,
                "1978/a.jpg",
                circa(),
                Some("Haus"),
                &who(),
                Some(&chalet),
            );
            assert_eq!(read_face_regions(&path), None, "{what} without faces");
            in_the_file(&format!("{what} without faces"));

            // Both again, then the place goes: the faces stay and no trace of the place does.
            write_provenance_with(
                &path,
                "1978/a.jpg",
                circa(),
                Some("Haus"),
                &who(),
                Some(&chalet),
                Some(&regions()),
            );
            write_provenance_with(
                &path,
                "1978/a.jpg",
                circa(),
                Some("Haus"),
                &who(),
                None,
                Some(&regions()),
            );
            let got = read_face_regions(&path).unwrap();
            assert!(close(&got, &regions()), "{what} without place: {got:?}");
            assert_eq!(gps(&path), None, "{what} without place");
            assert!(!ifd0_tags(&path).contains(&GPS_INFO), "{what}");
            let packet = &xmp_of(&path)[0];
            for gone in ["Iptc4xmpCore", "photoshop", "Interlaken"] {
                assert!(!packet.contains(gone), "{what}: {gone}");
            }
            let bytes = std::fs::read(&path).unwrap();
            assert!(
                !bytes.windows(6).any(|w| w == b"WGS-84"),
                "{what}: GPS datum left"
            );

            // A place without a position is only in the XMP, next to the faces.
            let oma = Place {
                name: "Bei Oma".into(),
                ..Default::default()
            };
            write_provenance_with(
                &path,
                "1978/a.jpg",
                circa(),
                Some("Haus"),
                &who(),
                Some(&oma),
                Some(&regions()),
            );
            assert_eq!(gps(&path), None, "{what} name only");
            assert!(close(&read_face_regions(&path).unwrap(), &regions()));
            assert!(xmp_of(&path)[0].contains("<Iptc4xmpCore:Location>Bei Oma<"));

            // Neither: no packet and no GPS, and the pixels never moved.
            write_provenance(&path, "1978/a.jpg", circa(), None, &[], None);
            assert!(xmp_of(&path).is_empty(), "{what}");
            assert_eq!(gps(&path), None, "{what}");
            assert_eq!(pixel_bytes(&path), bare, "{what} pixels at the end");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn regions_do_not_go_into_xmp_somebody_else_wrote() {
        let dir = scratch("exif_regions_foreign");
        let foreign = "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?><x:xmpmeta xmlns:x=\"adobe:ns:meta/\" x:xmptk=\"Other\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description rdf:about=\"\"/></rdf:RDF></x:xmpmeta><?xpacket end=\"w\"?>";
        let path = filed(&dir, ArchiveFormat::Jpeg);
        let mut jpg = std::fs::read(&path).unwrap();
        let at = scan_jpeg(&jpg).unwrap().insert_at;
        let mut segment = vec![0xff, 0xe1];
        let len = XMP_JPEG_HEADER.len() + foreign.len() + 2;
        segment.extend_from_slice(&(len as u16).to_be_bytes());
        segment.extend_from_slice(XMP_JPEG_HEADER);
        segment.extend_from_slice(foreign.as_bytes());
        jpg.splice(at..at, segment);
        std::fs::write(&path, jpg).unwrap();
        write_provenance_with(
            &path,
            "a.jpg",
            circa(),
            None,
            &who(),
            None,
            Some(&regions()),
        );
        assert_eq!(xmp_of(&path), [foreign]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
