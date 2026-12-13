//! Removing hidden details from pictures before they are sent (Settings >
//! Qubes OS features > "Remove hidden details from pictures I send").
//!
//! A photo carries who took it, with what, when and often where (EXIF, XMP,
//! IPTC, comments). This removes those blocks from JPEG, PNG, WebP and GIF files without
//! decoding or re-encoding the picture: only whole metadata segments or chunks
//! are left out, so the pixels are byte for byte what they were. Anything that
//! does not parse cleanly is returned unchanged by the caller, never half done.
//! Other file types (PDF, Office) are not handled.

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// The file without its metadata, or `None` when it is not a JPEG, PNG, WebP or GIF, has
/// nothing to remove, or is damaged (the caller then keeps the original).
pub fn strip(bytes: &[u8]) -> Option<Vec<u8>> {
    let stripped = if bytes.starts_with(&[0xFF, 0xD8]) {
        strip_jpeg(bytes)?
    } else if bytes.starts_with(PNG_SIGNATURE) {
        strip_png(bytes)?
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        strip_webp(bytes)?
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        strip_gif(bytes)?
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

/// WebP: the EXIF and XMP chunks go, and the two flags of the VP8X header
/// that announce them are cleared. The RIFF size is written again.
fn strip_webp(bytes: &[u8]) -> Option<Vec<u8>> {
    let declared = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
    let end = declared.checked_add(8)?;
    if end > bytes.len() || end < 12 {
        return None;
    }
    let mut out = bytes[..12].to_vec();
    let mut at = 12;
    while at < end {
        let kind = bytes.get(at..at + 4)?;
        let length = u32::from_le_bytes(bytes.get(at + 4..at + 8)?.try_into().ok()?) as usize;
        let chunk_end = at.checked_add(8)?.checked_add(length)?;
        let padded = chunk_end.checked_add(length % 2)?;
        if padded > end {
            return None;
        }
        match kind {
            b"EXIF" | b"XMP " => {}
            b"VP8X" if length >= 10 => {
                let mut chunk = bytes[at..padded].to_vec();
                chunk[8] &= !0x0C;
                out.extend_from_slice(&chunk);
            }
            _ => out.extend_from_slice(&bytes[at..padded]),
        }
        at = padded;
    }
    let size = u32::try_from(out.len() - 8).ok()?;
    out[4..8].copy_from_slice(&size.to_le_bytes());
    Some(out)
}

/// The end of a run of GIF data sub-blocks that starts at `at` (after the
/// zero-length block), or `None` when the file ends first.
fn gif_sub_blocks(bytes: &[u8], mut at: usize) -> Option<usize> {
    loop {
        let length = *bytes.get(at)? as usize;
        at += 1 + length;
        if length == 0 {
            return (at <= bytes.len()).then_some(at);
        }
    }
}

/// GIF: comment extensions and the XMP application extension go; the
/// animation loop count and everything that draws the picture stay.
fn strip_gif(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut at = 13;
    let screen = *bytes.get(10)?;
    if screen & 0x80 != 0 {
        at += 3 << ((screen & 7) + 1);
    }
    let mut out = bytes.get(..at)?.to_vec();
    loop {
        match *bytes.get(at)? {
            0x3B => {
                out.push(0x3B);
                return Some(out);
            }
            0x21 => {
                let label = *bytes.get(at + 1)?;
                let end = if label == 0xFE {
                    gif_sub_blocks(bytes, at + 2)?
                } else {
                    // Fixed-size first block (the application name for 0xFF),
                    // then data sub-blocks.
                    let first = *bytes.get(at + 2)? as usize;
                    let end = gif_sub_blocks(bytes, at + 2)?;
                    if label == 0xFF && bytes.get(at + 3..at + 3 + first) == Some(b"XMP DataXMP") {
                        at = end;
                        continue;
                    }
                    end
                };
                if label != 0xFE {
                    out.extend_from_slice(&bytes[at..end]);
                }
                at = end;
            }
            0x2C => {
                let packed = *bytes.get(at + 9)?;
                let mut end = at + 10;
                if packed & 0x80 != 0 {
                    end += 3 << ((packed & 7) + 1);
                }
                // One byte of LZW code size, then the data sub-blocks.
                let end = gif_sub_blocks(bytes, end + 1)?;
                out.extend_from_slice(bytes.get(at..end)?);
                at = end;
            }
            _ => return None,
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

    fn riff_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = kind.to_vec();
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        if data.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    fn webp(with_metadata: bool) -> Vec<u8> {
        let flags = if with_metadata { 0x2C } else { 0x20 };
        let mut body = b"WEBP".to_vec();
        body.extend(riff_chunk(b"VP8X", &[flags, 0, 0, 0, 1, 0, 0, 1, 0, 0]));
        body.extend(riff_chunk(b"ICCP", b"profile!"));
        if with_metadata {
            body.extend(riff_chunk(b"EXIF", b"GPS 51.5N"));
            body.extend(riff_chunk(b"XMP ", b"<x:xmpmeta/>"));
        }
        body.extend(riff_chunk(b"VP8 ", b"pixel-data"));
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend(body);
        out
    }

    fn gif(with_metadata: bool) -> Vec<u8> {
        let mut out = b"GIF89a".to_vec();
        out.extend_from_slice(&[1, 0, 1, 0, 0x80, 0, 0, 1, 2, 3, 4, 5, 6]);
        out.extend_from_slice(b"\x21\xFF\x0BNETSCAPE2.0\x03\x01\x00\x00\x00");
        if with_metadata {
            out.extend_from_slice(b"\x21\xFE\x08a secret\x00");
            out.extend_from_slice(b"\x21\xFF\x0BXMP DataXMP\x04abcd\x00");
        }
        out.extend_from_slice(&[0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x44, 0x01, 0, 0x3B]);
        out
    }

    #[test]
    fn a_webp_loses_exif_and_xmp_and_their_flags() {
        let after = strip(&webp(true)).unwrap();
        assert_eq!(after, webp(false));
        assert!(strip(&webp(false)).is_none());
        let mut cut = webp(true);
        cut.truncate(cut.len() - 5);
        assert!(strip(&cut).is_none());
    }

    #[test]
    fn a_gif_loses_comments_and_xmp_but_keeps_the_loop_and_the_picture() {
        let after = strip(&gif(true)).unwrap();
        assert_eq!(after, gif(false));
        assert!(strip(&gif(false)).is_none());
        let mut cut = gif(true);
        cut.truncate(cut.len() - 4);
        assert!(strip(&cut).is_none());
    }
}
