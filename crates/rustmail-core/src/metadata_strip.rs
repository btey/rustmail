//! Removing hidden details from pictures before they are sent (Settings >
//! Qubes OS features > "Remove hidden details from pictures I send").
//!
//! A photo carries who took it, with what, when and often where (EXIF, XMP,
//! IPTC, comments). This removes those blocks from JPEG and PNG files without
//! decoding or re-encoding the picture: only whole metadata segments or chunks
//! are left out, so the pixels are byte for byte what they were. Anything that
//! does not parse cleanly is returned unchanged by the caller, never half done.
//! Other file types (PDF, Office) are not handled.

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// The file without its metadata, or `None` when it is not a JPEG or PNG, has
/// nothing to remove, or is damaged (the caller then keeps the original).
pub fn strip(bytes: &[u8]) -> Option<Vec<u8>> {
    let stripped = if bytes.starts_with(&[0xFF, 0xD8]) {
        strip_jpeg(bytes)?
    } else if bytes.starts_with(PNG_SIGNATURE) {
        strip_png(bytes)?
    } else {
        return None;
    };
    (stripped.len() < bytes.len()).then_some(stripped)
}

/// Segments that hold metadata: EXIF and XMP (APP1), IPTC (APP13) and
/// comments. The colour profile (APP2) and the Adobe colour marker (APP14)
/// are kept, since they change how the picture looks.
fn jpeg_metadata(marker: u8) -> bool {
    matches!(marker, 0xE1 | 0xED | 0xFE)
}

fn strip_jpeg(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&bytes[..2]);
    let mut at = 2;
    loop {
        // Fill bytes before a marker are allowed.
        while bytes.get(at) == Some(&0xFF) && bytes.get(at + 1) == Some(&0xFF) {
            at += 1;
        }
        if bytes.get(at) != Some(&0xFF) {
            return None;
        }
        let marker = *bytes.get(at + 1)?;
        match marker {
            // The scan: everything from here on is picture data.
            0xDA => {
                out.extend_from_slice(&bytes[at..]);
                return Some(out);
            }
            // The end without a scan, and markers that stand alone.
            0xD9 => {
                out.extend_from_slice(&bytes[at..]);
                return Some(out);
            }
            0x01 | 0xD0..=0xD7 => {
                out.extend_from_slice(&bytes[at..at + 2]);
                at += 2;
            }
            _ => {
                let length = usize::from(u16::from_be_bytes([
                    *bytes.get(at + 2)?,
                    *bytes.get(at + 3)?,
                ]));
                if length < 2 || at + 2 + length > bytes.len() {
                    return None;
                }
                if !jpeg_metadata(marker) {
                    out.extend_from_slice(&bytes[at..at + 2 + length]);
                }
                at += 2 + length;
            }
        }
    }
}

/// Chunks that hold text, time or EXIF.
fn png_metadata(kind: &[u8]) -> bool {
    matches!(kind, b"tEXt" | b"zTXt" | b"iTXt" | b"eXIf" | b"tIME")
}

fn strip_png(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(PNG_SIGNATURE);
    let mut at = PNG_SIGNATURE.len();
    loop {
        let length = u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as usize;
        let kind = bytes.get(at + 4..at + 8)?;
        let end = at.checked_add(12)?.checked_add(length)?;
        if end > bytes.len() {
            return None;
        }
        if !png_metadata(kind) {
            out.extend_from_slice(&bytes[at..end]);
        }
        let last = kind == b"IEND";
        at = end;
        if last {
            // Anything after the end of the picture is not kept.
            return Some(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(marker: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![0xFF, marker];
        out.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    fn jpeg(with_metadata: bool) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8];
        out.extend(segment(0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0"));
        if with_metadata {
            out.extend(segment(0xE1, b"Exif\0\0GPS 51.5N 0.1W Canon"));
            out.extend(segment(0xED, b"Photoshop 3.0 IPTC name"));
            out.extend(segment(0xFE, b"made by someone"));
        }
        out.extend(segment(0xE2, b"ICC_PROFILE\0\x01\x01profile"));
        out.extend(segment(0xDB, &[0; 65]));
        out.extend(segment(0xDA, &[0, 1, 2, 3]));
        out.extend_from_slice(&[0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD9]);
        out
    }

    fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = (data.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&[0, 0, 0, 0]);
        out
    }

    fn png(with_metadata: bool) -> Vec<u8> {
        let mut out = PNG_SIGNATURE.to_vec();
        out.extend(chunk(b"IHDR", &[0; 13]));
        if with_metadata {
            out.extend(chunk(b"tEXt", b"Author\0Someone"));
            out.extend(chunk(b"eXIf", b"MM\0*GPS"));
            out.extend(chunk(b"tIME", &[7, 232, 1, 2, 3, 4, 5]));
        }
        out.extend(chunk(b"IDAT", b"pixels"));
        out.extend(chunk(b"IEND", b""));
        out
    }

    #[test]
    fn a_jpeg_loses_exif_iptc_and_comments_and_keeps_everything_else() {
        let before = jpeg(true);
        let after = strip(&before).unwrap();
        assert_eq!(after, jpeg(false));
        let text = String::from_utf8_lossy(&after);
        assert!(!text.contains("GPS") && !text.contains("Photoshop") && !text.contains("someone"));
        assert!(text.contains("ICC_PROFILE"));
        // The scan data, with its escaped 0xFF, is untouched.
        assert!(after.ends_with(&[0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD9]));
    }

    #[test]
    fn a_png_loses_text_time_and_exif_chunks_only() {
        let after = strip(&png(true)).unwrap();
        assert_eq!(after, png(false));
        assert!(String::from_utf8_lossy(&after).contains("pixels"));
    }

    #[test]
    fn files_with_nothing_to_remove_other_types_and_damage_are_left_alone() {
        assert!(strip(&jpeg(false)).is_none());
        assert!(strip(&png(false)).is_none());
        assert!(strip(b"%PDF-1.4 something").is_none());
        assert!(strip(b"").is_none());
        // Truncated inside a segment or a chunk: no half-stripped file.
        let mut broken = jpeg(true);
        broken.truncate(30);
        assert!(strip(&broken).is_none());
        let mut broken = png(true);
        broken.truncate(40);
        assert!(strip(&broken).is_none());
        // A length that points past the end.
        let mut lie = vec![0xFF, 0xD8, 0xFF, 0xE1, 0xFF, 0xFF, 1, 2];
        assert!(strip(&lie).is_none());
        lie.clear();
        assert!(strip(&lie).is_none());
    }
}
