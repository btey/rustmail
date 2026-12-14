//! Removing hidden details from pictures before they are sent (Settings >
//! Qubes OS features > "Remove hidden details from pictures I send").
//!
//! A photo carries who took it, with what, when and often where (EXIF, XMP,
//! IPTC, comments). This removes those blocks from JPEG, PNG, WebP and GIF files, and
//! blanks the author, program and date strings of a PDF in place, without
//! decoding or re-encoding the picture: only whole metadata segments or chunks
//! are left out, so the pixels are byte for byte what they were. Anything that
//! does not parse cleanly is returned unchanged by the caller, never half done.
//! Office documents (zip files) are not handled.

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
    } else if bytes.starts_with(b"%PDF-") {
        strip_pdf(bytes)?
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        strip_gif(bytes)?
    } else {
        return None;
    };
    (stripped != bytes).then_some(stripped)
}

/// Segments that hold metadata: EXIF and XMP (APP1), IPTC (APP13) and
/// comments. The colour profile (APP2) and the Adobe colour marker (APP14)
/// are kept, since they change how the picture looks.
fn jpeg_metadata(marker: u8) -> bool {
    // APP1 (EXIF, XMP), APP3 to APP12 (maker notes, picture info), APP13
    // (IPTC), APP15 and comments. APP11 also carries C2PA credentials.
    matches!(marker, 0xE1 | 0xE3..=0xED | 0xEF | 0xFE)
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
                // Whatever follows the end of the picture (a second picture,
                // a motion clip, notes) is not part of it and is left out.
                let end = jpeg_end(bytes, at).unwrap_or(bytes.len());
                out.extend_from_slice(&bytes[at..end]);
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

/// Where the picture ends (after its end marker), starting at the first scan
/// header at `at`; `None` when the marker is not found.
fn jpeg_end(bytes: &[u8], mut at: usize) -> Option<usize> {
    loop {
        // A marker segment with a length: the scan header, or a table
        // between the scans of a progressive picture.
        let length = usize::from(u16::from_be_bytes([
            *bytes.get(at + 2)?,
            *bytes.get(at + 3)?,
        ]));
        at += 2 + length;
        // The coded data up to the next marker.
        loop {
            if *bytes.get(at)? != 0xFF {
                at += 1;
                continue;
            }
            match *bytes.get(at + 1)? {
                0x00 | 0xD0..=0xD7 => at += 2,
                0xFF => at += 1,
                0xD9 => return Some(at + 2),
                _ => break,
            }
        }
    }
}

/// Chunks that hold text, time or EXIF.
fn png_metadata(kind: &[u8]) -> bool {
    matches!(
        kind,
        b"tEXt" | b"zTXt" | b"iTXt" | b"eXIf" | b"tIME" | b"caBX"
    )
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

/// The keys of a PDF's information dictionary that say who made the file, with
/// what and when. `/Title` is not here: it also names bookmarks.
const PDF_KEYS: [&[u8]; 7] = [
    b"/Author",
    b"/Creator",
    b"/Producer",
    b"/Subject",
    b"/Keywords",
    b"/CreationDate",
    b"/ModDate",
];

/// PDF: the strings of `PDF_KEYS` and the XMP packet are overwritten with
/// blanks of the same length, so every offset in the file stays right. Only
/// what is written in plain text is found: a PDF that keeps its information in
/// a compressed object stream, or an encrypted one, is left as it was.
fn strip_pdf(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = bytes.to_vec();
    for key in PDF_KEYS {
        let mut from = 0;
        while let Some(found) = find(&out, key, from) {
            from = found + key.len();
            let mut at = from;
            if !matches!(
                out.get(at),
                Some(b' ' | b'\t' | b'\r' | b'\n' | b'(' | b'<')
            ) {
                continue;
            }
            while matches!(out.get(at), Some(b' ' | b'\t' | b'\r' | b'\n')) {
                at += 1;
            }
            match out.get(at) {
                Some(b'(') => {
                    let mut depth = 0usize;
                    let mut i = at;
                    let mut end = None;
                    while i < out.len() && i < at + 4096 {
                        match out[i] {
                            b'\\' => i += 1,
                            b'(' => depth += 1,
                            b')' => {
                                depth -= 1;
                                if depth == 0 {
                                    end = Some(i);
                                    break;
                                }
                            }
                            _ => {}
                        }
                        i += 1;
                    }
                    if let Some(end) = end {
                        out[at + 1..end].fill(b' ');
                        from = end;
                    }
                }
                Some(b'<') if out.get(at + 1) != Some(&b'<') => {
                    if let Some(len) = out[at..].iter().take(4096).position(|&b| b == b'>') {
                        out[at + 1..at + len].fill(b'0');
                        from = at + len;
                    }
                }
                _ => {}
            }
        }
    }
    // The XMP packet: the text between the opening and closing tag.
    let mut from = 0;
    while let Some(start) = find(&out, b"<x:xmpmeta", from) {
        let Some(close) = find(&out, b"</x:xmpmeta>", start) else {
            break;
        };
        let Some(open_end) = out[start..close].iter().position(|&b| b == b'>') else {
            break;
        };
        out[start + open_end + 1..close].fill(b' ');
        from = close + 1;
    }
    (out != bytes).then_some(out)
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack
        .get(from..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|at| at + from)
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
            b"EXIF" | b"XMP " | b"C2PA" => {}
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
            out.extend(segment(0xEB, b"JUMBF c2pa credentials"));
            out.extend(segment(0xEC, b"Ducky camera"));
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

    #[test]
    fn a_jpeg_loses_what_follows_its_end_marker() {
        let mut with_extra = jpeg(true);
        with_extra.extend_from_slice(b"MOTION CLIP and notes");
        assert_eq!(strip(&with_extra).unwrap(), jpeg(false));
        // Two scans (a progressive picture) are both kept.
        let mut two = jpeg(false);
        two.truncate(two.len() - 2);
        two.extend(segment(0xC4, &[0, 1, 2]));
        two.extend(segment(0xDA, &[0, 1]));
        two.extend_from_slice(&[0x55, 0xFF, 0xD0, 0x66, 0xFF, 0xD9, b'x']);
        let after = strip(&two).unwrap();
        assert_eq!(after.len(), two.len() - 1);
        assert!(after.ends_with(&[0x66, 0xFF, 0xD9]));
    }

    #[test]
    fn a_pdf_keeps_its_size_and_loses_author_program_dates_and_xmp() {
        let pdf = b"%PDF-1.4\n1 0 obj\n<< /Author (Jane \\(Doe\\) Smith) /Producer(Word 16) /Title (Chapter) /CreationDate (D:20240101120000Z) /Keywords <4142> >>\nendobj\n2 0 obj\n<</Type/Metadata>>\nstream\n<?xpacket begin?><x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><dc:creator>Jane</dc:creator></x:xmpmeta><?xpacket end?>\nendstream\nendobj\ntrailer << /Authority (kept) >>\n%%EOF\n".to_vec();
        let after = strip(&pdf).unwrap();
        assert_eq!(after.len(), pdf.len());
        let text = String::from_utf8_lossy(&after);
        assert!(!text.contains("Jane") && !text.contains("Word") && !text.contains("2024"));
        assert!(!text.contains("AB") && text.contains("<4142>".replace("4142", "0000").as_str()));
        assert!(
            text.contains("/Title (Chapter)"),
            "titles stay: they name bookmarks"
        );
        assert!(text.contains("/Authority (kept)"));
        assert!(text.contains("<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">"));
        assert!(text.contains("</x:xmpmeta>"));
        assert!(strip(&after).is_none(), "a second run finds nothing more");
        assert!(strip(b"%PDF-1.4\n1 0 obj\n<< >>\nendobj\n").is_none());
    }
}
