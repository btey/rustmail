//! Removing hidden details from pictures before they are sent (Settings >
//! Qubes OS features > "Remove hidden details from pictures I send").
//!
//! A photo carries who took it, with what, when and often where (EXIF, XMP,
//! IPTC, comments). This removes those blocks from JPEG, PNG, WebP and GIF files, and
//! blanks the author, program and date strings of a PDF in place, without
//! decoding or re-encoding the picture: only whole metadata segments or chunks
//! are left out, so the pixels are byte for byte what they were. Anything that
//! does not parse cleanly is returned unchanged by the caller, never half done.
//! An Office document (OOXML or OpenDocument zip) gets empty property files.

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
    } else if bytes.starts_with(b"RIFF") && matches!(bytes.get(8..12), Some(b"WAVE" | b"AVI ")) {
        strip_riff(bytes)?
    } else if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        strip_matroska(bytes)?
    } else if bytes.starts_with(b"OggS") {
        strip_ogg(bytes)?
    } else if bytes.starts_with(&[0x1F, 0x8B, 8]) {
        strip_gzip(bytes)?
    } else if bytes.starts_with(b"FORM") && matches!(bytes.get(8..12), Some(b"AIFF" | b"AIFC")) {
        strip_aiff(bytes)?
    } else if bytes.starts_with(b"fLaC") {
        strip_flac(bytes)?
    } else if bytes.starts_with(b"{\\rtf") {
        strip_rtf(bytes)?
    } else if bytes.starts_with(b"%PDF-") {
        strip_pdf(bytes)?
    } else if bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*") {
        strip_tiff(bytes)?
    } else if bytes.get(4..8) == Some(b"ftyp") {
        strip_mp4(bytes)?
    } else if looks_like_svg(bytes) {
        strip_svg(bytes)?
    } else if bytes.starts_with(b"ID3")
        || bytes.len() > 128
            && bytes[bytes.len() - 128..].starts_with(b"TAG")
            && looks_like_mp3(bytes)
        || bytes.len() > 32
            && bytes[bytes.len() - 32..bytes.len() - 24] == *b"APETAGEX"
            && looks_like_mp3(bytes)
    {
        strip_mp3(bytes)?
    } else if bytes.starts_with(b"PK\x03\x04") {
        strip_zip(bytes)?
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        strip_gif(bytes)?
    } else if looks_like_tar(bytes) {
        strip_tar(bytes)?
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

/// The Orientation value (2 to 8; 1 means upright and needs no record) in
/// the TIFF structure of an EXIF block.
fn exif_orientation(tiff: &[u8]) -> Option<u16> {
    let big = match tiff.get(..2)? {
        b"MM" => true,
        b"II" => false,
        _ => return None,
    };
    let u16_at = |at: usize| -> Option<u16> {
        let b: [u8; 2] = tiff.get(at..at + 2)?.try_into().ok()?;
        Some(if big {
            u16::from_be_bytes(b)
        } else {
            u16::from_le_bytes(b)
        })
    };
    let ifd = {
        let b: [u8; 4] = tiff.get(4..8)?.try_into().ok()?;
        (if big {
            u32::from_be_bytes(b)
        } else {
            u32::from_le_bytes(b)
        }) as usize
    };
    for i in 0..usize::from(u16_at(ifd)?).min(256) {
        let at = ifd.checked_add(2 + 12 * i)?;
        if u16_at(at)? == 0x0112 && u16_at(at + 2)? == 3 {
            let value = u16_at(at + 8)?;
            return (2..=8).contains(&value).then_some(value);
        }
    }
    None
}

/// An APP1 EXIF segment that holds only the Orientation tag.
fn exif_with_only_orientation(turn: u16) -> Vec<u8> {
    let mut out = vec![0xFF, 0xE1, 0, 34];
    out.extend_from_slice(b"Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01");
    out.extend_from_slice(&turn.to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    out
}

/// The same one-tag EXIF structure without the JPEG wrapper, as PNG and WebP
/// keep it.
fn exif_tiff_with_only_orientation(turn: u16) -> Vec<u8> {
    exif_with_only_orientation(turn)[10..].to_vec()
}

/// The turn recorded in the EXIF bytes of a PNG or WebP chunk (some writers
/// put the `Exif\0\0` prefix in front, as JPEG does).
fn chunk_orientation(data: &[u8]) -> Option<u16> {
    let tiff = data.strip_prefix(b"Exif\0\0").unwrap_or(data);
    exif_orientation(tiff)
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
                // APP2 also holds the colour profile (kept) and, in a photo from
                // a phone, the "multi-picture" index of further pictures.
                let extra = marker == 0xE2
                    && bytes
                        .get(at + 4..at + 8)
                        .is_some_and(|id| id == b"MPF\0" || id == b"FPXR")
                    // The JFIF extension holds a thumbnail of the picture.
                    || marker == 0xE0
                        && bytes.get(at + 4..at + 8).is_some_and(|id| id == b"JFXX");
                if !jpeg_metadata(marker) && !extra {
                    out.extend_from_slice(&bytes[at..at + 2 + length]);
                } else if marker == 0xE1 {
                    // The picture's turn (a phone held upright) is not a
                    // detail: it is kept in an EXIF block that holds nothing else.
                    let body = bytes.get(at + 4..at + 2 + length).unwrap_or_default();
                    if let Some(turn) = body.strip_prefix(b"Exif\0\0").and_then(exif_orientation) {
                        out.extend_from_slice(&exif_with_only_orientation(turn));
                    }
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
    // Ancillary chunks (a lower-case first letter) that this program does not
    // know are tool-specific notes and go; those that change how the picture
    // looks or moves stay.
    const KEEP: [&[u8; 4]; 19] = [
        b"gAMA", b"cHRM", b"sRGB", b"iCCP", b"sBIT", b"cICP", b"mDCV", b"cLLI", b"bKGD", b"hIST",
        b"tRNS", b"pHYs", b"sPLT", b"acTL", b"fcTL", b"fdAT", b"oFFs", b"pCAL", b"sCAL",
    ];
    matches!(
        kind,
        b"tEXt" | b"zTXt" | b"iTXt" | b"eXIf" | b"tIME" | b"caBX"
    ) || kind.first().is_some_and(|b| b & 0x20 != 0)
        && !KEEP.iter().any(|keep| keep.as_slice() == kind)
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
        if kind == b"eXIf" {
            // A phone photo saved as PNG still needs its turn.
            if let Some(turn) = chunk_orientation(&bytes[at + 8..end - 4]) {
                let mut chunk = Vec::from(&b"eXIf"[..]);
                chunk.extend_from_slice(&exif_tiff_with_only_orientation(turn));
                out.extend_from_slice(&((chunk.len() - 4) as u32).to_be_bytes());
                out.extend_from_slice(&chunk);
                out.extend_from_slice(&crc32(&chunk).to_be_bytes());
            }
        } else if !png_metadata(kind) {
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
/// Overwrites the literal `(...)` or hex `<...>` string that starts at `at`
/// with blanks of the same length. Returns where it ended.
fn blank_pdf_string(out: &mut [u8], at: usize) -> Option<usize> {
    match out.get(at) {
        Some(b'(') => {
            let mut depth = 0usize;
            let mut i = at;
            while i < out.len() && i < at + 4096 {
                match out[i] {
                    b'\\' => i += 1,
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            out[at + 1..i].fill(b' ');
                            return Some(i);
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            None
        }
        Some(b'<') if out.get(at + 1) != Some(&b'<') => {
            let len = out[at..].iter().take(4096).position(|&b| b == b'>')?;
            out[at + 1..at + len].fill(b'0');
            Some(at + len)
        }
        _ => None,
    }
}

fn strip_pdf(bytes: &[u8]) -> Option<Vec<u8>> {
    // The strings of an encrypted file are ciphertext: blanking them would
    // damage it.
    if find(bytes, b"/Encrypt", 0).is_some() {
        return None;
    }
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
            if let Some(end) = blank_pdf_string(&mut out, at) {
                from = end;
            } else if out.get(at).is_some_and(u8::is_ascii_digit) {
                // An indirect value (`/Author 12 0 R`): the string sits in
                // the object `12 0 obj`.
                let reference = out[at..].iter().take(32).copied().collect::<Vec<_>>();
                let text = String::from_utf8_lossy(&reference).into_owned();
                let mut parts = text.split_ascii_whitespace();
                if let (Some(number), Some(generation), Some("R")) = (
                    parts.next(),
                    parts.next(),
                    parts.next().map(|r| r.trim_end()),
                ) {
                    for separator in ["\n", "\r"] {
                        let header = format!("{separator}{number} {generation} obj");
                        if let Some(object) = find(&out, header.as_bytes(), 0) {
                            let mut inner = object + header.len();
                            while matches!(out.get(inner), Some(b' ' | b'\t' | b'\r' | b'\n')) {
                                inner += 1;
                            }
                            blank_pdf_string(&mut out, inner);
                            break;
                        }
                    }
                }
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

/// What replaces the property files of an Office document: valid, empty.
fn office_replacement(name: &str) -> Option<&'static [u8]> {
    Some(match name {
        "docProps/core.xml" => br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties"/>"#,
        "docProps/app.xml" => br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Properties xmlns="http://schemas.openxmlformats.org/officeDocument/2006/extended-properties"/>"#,
        "docProps/custom.xml" => br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Properties xmlns="http://schemas.openxmlformats.org/officeDocument/2006/custom-properties"/>"#,
        "meta.xml" => br#"<?xml version="1.0" encoding="UTF-8"?><office:document-meta xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" office:version="1.2"><office:meta/></office:document-meta>"#,
        // OpenDocument view settings: they name the printer (often on the
        // office network) and the last place the cursor was.
        // The small preview picture of the first page can show text that was
        // deleted afterwards. A file of no bytes shows no preview.
        "docProps/thumbnail.jpeg" | "docProps/thumbnail.jpg" | "docProps/thumbnail.png"
        | "Thumbnails/thumbnail.png" => b"",
        "settings.xml" => br#"<?xml version="1.0" encoding="UTF-8"?><office:document-settings xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" office:version="1.2"/>"#,
        _ => return None,
    })
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn le16(bytes: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as usize)
}

fn le32(bytes: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as usize)
}

/// Extra-field ids that carry file times and the owner's numeric ids: the
/// extended timestamp, NTFS times and the two Unix owner fields.
const ZIP_EXTRAS: [u16; 5] = [0x5455, 0x000A, 0x7875, 0x7855, 0x5855];

/// Blanks the unknown-to-readers parts of an extra-field area in place:
/// timestamp and owner fields get an unused id and a zero body.
fn zip_clean_extra(out: &mut [u8], from: usize, len: usize) -> Option<()> {
    let end = from.checked_add(len)?;
    if end > out.len() {
        return None;
    }
    let mut at = from;
    while at + 4 <= end {
        let id = le16(out, at)? as u16;
        let size = le16(out, at + 2)?;
        let body = at + 4;
        if body + size > end {
            return None;
        }
        if ZIP_EXTRAS.contains(&id) {
            out[at..at + 2].copy_from_slice(&0x7A7Au16.to_le_bytes());
            out[body..body + size].fill(0);
        }
        at = body + size;
    }
    Some(())
}

/// Any zip file: the file times of its entries are set to 1 January 1980, the
/// timestamp and owner extra fields and the comments are zeroed, in place and
/// without changing a size or an offset. A zip that does not parse cleanly
/// keeps whatever was changed before the problem was met only in the copy the
/// caller discards (`None`).
fn zip_clean(out: &mut [u8]) -> Option<()> {
    let search_from = out.len().saturating_sub(22 + 65535);
    let eocd = (search_from..=out.len().checked_sub(22)?)
        .rev()
        .find(|&at| out[at..].starts_with(b"PK\x05\x06"))?;
    let count = le16(out, eocd + 10)?;
    let dir_at = le32(out, eocd + 16)?;
    if count == 0xFFFF || dir_at == 0xFFFF_FFFF {
        return None;
    }
    let comment = le16(out, eocd + 20)?;
    if eocd + 22 + comment > out.len() {
        return None;
    }
    out[eocd + 22..eocd + 22 + comment].fill(0);
    let mut at = dir_at;
    for _ in 0..count {
        if out.get(at..at + 4)? != b"PK\x01\x02" {
            return None;
        }
        if le16(out, at + 8)? & 1 != 0 {
            // An encrypted entry's password check uses its time or checksum.
            return None;
        }
        let (name, extra, note) = (
            le16(out, at + 28)?,
            le16(out, at + 30)?,
            le16(out, at + 32)?,
        );
        let local = le32(out, at + 42)?;
        out[at + 12..at + 16].copy_from_slice(&[0, 0, 0x21, 0]);
        zip_clean_extra(out, at + 46 + name, extra)?;
        let note_at = at + 46 + name + extra;
        out.get(note_at..note_at.checked_add(note)?)?;
        out[note_at..note_at + note].fill(0);
        if out.get(local..local + 4)? != b"PK\x03\x04" {
            return None;
        }
        let (lname, lextra) = (le16(out, local + 26)?, le16(out, local + 28)?);
        out[local + 10..local + 14].copy_from_slice(&[0, 0, 0x21, 0]);
        zip_clean_extra(out, local + 30 + lname, lextra)?;
        at = note_at + note;
    }
    Some(())
}

/// A zip file: an Office or OpenDocument file also gets empty property files;
/// every zip gets neutral times, owners and comments (see `zip_clean`).
fn strip_zip(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = strip_office(bytes).unwrap_or_else(|| bytes.to_vec());
    zip_clean(&mut out)?;
    (out != bytes).then_some(out)
}

/// An EPUB package file: the text of the creator, contributor, publisher,
/// date and rights elements is replaced by spaces (the title stays).
fn blank_opf(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = bytes.to_vec();
    for name in ["creator", "contributor", "publisher", "date", "rights"] {
        let open = format!("<dc:{name}");
        let close = format!("</dc:{name}>");
        let mut from = 0;
        while let Some(start) = find(bytes, open.as_bytes(), from) {
            let Some(tag_end) = find(bytes, b">", start) else {
                break;
            };
            from = tag_end;
            if bytes[tag_end - 1] == b'/' {
                continue;
            }
            let Some(stop) = find(bytes, close.as_bytes(), tag_end) else {
                break;
            };
            for byte in &mut out[tag_end + 1..stop] {
                if !matches!(*byte, b'\n' | b'\r') {
                    *byte = b' ';
                }
            }
            from = stop;
        }
    }
    // Sort names (`opf:file-as="Doe, Jane"`) and the last-modified date.
    let mut from = 0;
    while let Some(at) = find(bytes, b"file-as=\"", from) {
        let value = at + 9;
        let Some(len) = bytes
            .get(value..)
            .and_then(|rest| rest.iter().take(512).position(|&b| b == b'"'))
        else {
            break;
        };
        out[value..value + len].fill(b' ');
        from = value + len;
    }
    let mut from = 0;
    while let Some(at) = find(bytes, b"dcterms:modified", from) {
        from = at + 1;
        let (Some(gt), Some(stop)) = (find(bytes, b">", at), find(bytes, b"</meta>", at)) else {
            break;
        };
        if gt < stop && bytes[gt - 1] != b'/' {
            out[gt + 1..stop].fill(b' ');
        }
    }
    // The author in the table of contents (`.ncx`): `<docAuthor><text>…`.
    let mut from = 0;
    while let Some(at) = find(bytes, b"<docAuthor", from) {
        from = at + 1;
        let (Some(open), Some(stop)) =
            (find(bytes, b"<text>", at), find(bytes, b"</docAuthor>", at))
        else {
            break;
        };
        if let Some(close) = find(bytes, b"</text>", open)
            && close < stop
        {
            out[open + 6..close].fill(b' ');
        }
    }
    (out != bytes).then_some(out)
}

/// Parts of an Office file that name the people who commented or changed text.
fn is_author_part(name: &str) -> bool {
    let word = name.strip_prefix("word/").is_some_and(|rest| {
        !rest.contains('/') && rest.ends_with(".xml") && !rest.starts_with("theme")
    });
    word || (name.starts_with("xl/comments") && name.ends_with(".xml"))
        || name.starts_with("xl/threadedComments/")
        || name == "xl/persons/person.xml"
        || name.starts_with("ppt/comments/")
        || name == "ppt/commentAuthors.xml"
}

/// The values of the attributes in `keys` and the text of `<author>` elements
/// are emptied. `None` when nothing needed it.
fn blank_authors(name: &str, xml: &[u8]) -> Option<Vec<u8>> {
    let mut keys: Vec<&[u8]> = vec![
        b"w:author",
        b"w:initials",
        b"author",
        b"initials",
        b"displayName",
        b"userId",
    ];
    if name == "ppt/commentAuthors.xml" {
        keys.push(b"name");
    }
    let mut out = Vec::with_capacity(xml.len());
    let mut at = 0;
    while at < xml.len() {
        let rest = &xml[at..];
        let hit = if rest[0] == b' ' || rest[0] == b'\n' || rest[0] == b'\t' {
            keys.iter().find_map(|key| {
                let after = rest.get(1..)?.strip_prefix(*key)?.strip_prefix(b"=")?;
                let quote = *after.first().filter(|q| **q == b'"' || **q == b'\'')?;
                Some((1 + key.len() + 1, quote))
            })
        } else {
            None
        };
        if let Some((head, quote)) = hit {
            // Keep the name and the opening quote, drop the value.
            let value = &rest[head + 1..];
            if let Some(len) = value.iter().position(|&b| b == quote) {
                out.extend_from_slice(&rest[..head + 1]);
                at += head + 1 + len;
                continue;
            }
        }
        if rest.starts_with(b"<author>")
            && let Some(len) = find(rest, b"</author>", 0)
        {
            out.extend_from_slice(b"<author>");
            at += len;
            continue;
        }
        out.push(rest[0]);
        at += 1;
    }
    (out != xml).then_some(out)
}

/// The largest picture inside a document that is looked at (bigger ones are
/// copied as they are).
const MAX_PICTURE: u64 = 32 * 1024 * 1024;

/// The entry at local header `lho`, when it is a picture or sound file in a
/// media folder (stored or deflated) that has hidden details to remove: its
/// new compression method, data, checksum and size. Anything else is `None`
/// and the entry is copied as it is.
fn picture_entry(
    bytes: &[u8],
    lho: usize,
    flags: usize,
    csize: usize,
    usize_: usize,
) -> Option<(u16, Vec<u8>, u32, u32)> {
    use std::io::{Read, Write};
    if flags & 8 != 0 || le16(bytes, lho + 6)? & 1 != 0 {
        return None;
    }
    let method = le16(bytes, lho + 8)?;
    let (n, e) = (le16(bytes, lho + 26)?, le16(bytes, lho + 28)?);
    let name = std::str::from_utf8(bytes.get(lho + 30..lho + 30 + n)?).ok()?;
    let opf = name.ends_with(".opf") || name.ends_with(".ncx");
    let authors = is_author_part(name);
    if !(opf || authors || name.contains("media/") || name.starts_with("Pictures/")) {
        return None;
    }
    let data_at = lho + 30 + n + e;
    let data = bytes.get(data_at..data_at.checked_add(csize)?)?;
    let plain = match method {
        0 => data.to_vec(),
        8 => {
            if usize_ as u64 > MAX_PICTURE {
                return None;
            }
            let mut plain = Vec::new();
            flate2::read::DeflateDecoder::new(data)
                .take(MAX_PICTURE + 1)
                .read_to_end(&mut plain)
                .ok()?;
            if plain.len() != usize_ {
                return None;
            }
            plain
        }
        _ => return None,
    };
    let new = if opf {
        blank_opf(&plain)?
    } else if authors {
        blank_authors(name, &plain)?
    } else {
        if plain.starts_with(b"PK") {
            return None;
        }
        strip(&plain)?
    };
    let packed = if method == 8 {
        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&new).ok()?;
        encoder.finish().ok()?
    } else {
        new.clone()
    };
    Some((
        method as u16,
        packed,
        crc32(&new),
        u32::try_from(new.len()).ok()?,
    ))
}

/// An Office document is a zip file; its author, program and dates are in a few
/// small property files (`docProps/core.xml`, `docProps/app.xml`,
/// `docProps/custom.xml`, or `meta.xml` in OpenDocument). Those entries are
/// replaced by empty ones and everything else is copied as it is, compressed
/// bytes included. A zip that is not an Office document, is encrypted, uses
/// zip64 or does not parse cleanly is left alone.
fn strip_office(bytes: &[u8]) -> Option<Vec<u8>> {
    // The end-of-central-directory record.
    let search_from = bytes.len().saturating_sub(22 + 65535);
    let eocd = (search_from..=bytes.len().checked_sub(22)?)
        .rev()
        .find(|&at| bytes[at..].starts_with(b"PK\x05\x06"))?;
    let count = le16(bytes, eocd + 10)?;
    let dir_size = le32(bytes, eocd + 12)?;
    let dir_at = le32(bytes, eocd + 16)?;
    if count == 0xFFFF || dir_size == 0xFFFF_FFFF || dir_at == 0xFFFF_FFFF {
        return None;
    }
    let mut at = dir_at;
    let mut entries = Vec::new();
    for _ in 0..count {
        if bytes.get(at..at + 4)? != b"PK\x01\x02" {
            return None;
        }
        let flags = le16(bytes, at + 8)?;
        let (csize, usize_, lho) = (
            le32(bytes, at + 20)?,
            le32(bytes, at + 24)?,
            le32(bytes, at + 42)?,
        );
        let (n, e, c) = (
            le16(bytes, at + 28)?,
            le16(bytes, at + 30)?,
            le16(bytes, at + 32)?,
        );
        if flags & 1 != 0 || csize == 0xFFFF_FFFF || usize_ == 0xFFFF_FFFF || lho == 0xFFFF_FFFF {
            return None;
        }
        let name = std::str::from_utf8(bytes.get(at + 46..at + 46 + n)?)
            .ok()?
            .to_owned();
        entries.push((at, 46 + n + e + c, name, flags, csize, lho));
        at += 46 + n + e + c;
    }
    let is_office = entries
        .iter()
        .any(|entry| entry.2 == "[Content_Types].xml" || entry.2 == "mimetype");
    if !is_office
        || !entries
            .iter()
            .any(|entry| office_replacement(&entry.2).is_some() || entry.2.ends_with(".opf"))
    {
        return None;
    }
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut directory: Vec<u8> = Vec::new();
    for (cd_at, cd_len, name, flags, csize, lho) in entries {
        let offset = u32::try_from(out.len()).ok()?;
        if bytes.get(lho..lho + 4)? != b"PK\x03\x04" {
            return None;
        }
        let record = bytes.get(cd_at..cd_at + cd_len)?;
        let mut record = record.to_vec();
        if let Some(new) = office_replacement(&name) {
            let n = name.len();
            let (time, date) = (
                bytes.get(lho + 10..lho + 12)?,
                bytes.get(lho + 12..lho + 14)?,
            );
            let crc = crc32(new);
            let len = new.len() as u32;
            let utf8 = (flags & 0x0800) as u16;
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&utf8.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(time);
            out.extend_from_slice(date);
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(n as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(new);
            record.truncate(46 + n);
            record[6..8].copy_from_slice(&20u16.to_le_bytes());
            record[8..10].copy_from_slice(&utf8.to_le_bytes());
            record[10..12].copy_from_slice(&0u16.to_le_bytes());
            record[16..20].copy_from_slice(&crc.to_le_bytes());
            record[20..24].copy_from_slice(&len.to_le_bytes());
            record[24..28].copy_from_slice(&len.to_le_bytes());
            record[30..32].copy_from_slice(&0u16.to_le_bytes());
            record[32..34].copy_from_slice(&0u16.to_le_bytes());
        } else if let Some((method, packed, crc, len)) =
            picture_entry(bytes, lho, flags, csize, le32(&record, 24)?)
        {
            // A picture inside the document: its own hidden details go.
            let (n, e) = (le16(bytes, lho + 26)?, le16(bytes, lho + 28)?);
            let data_at = lho + 30 + n + e;
            let packed_len = u32::try_from(packed.len()).ok()?;
            let start = out.len();
            out.extend_from_slice(bytes.get(lho..data_at)?);
            out[start + 8..start + 10].copy_from_slice(&method.to_le_bytes());
            out[start + 14..start + 18].copy_from_slice(&crc.to_le_bytes());
            out[start + 18..start + 22].copy_from_slice(&packed_len.to_le_bytes());
            out[start + 22..start + 26].copy_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&packed);
            record[10..12].copy_from_slice(&method.to_le_bytes());
            record[16..20].copy_from_slice(&crc.to_le_bytes());
            record[20..24].copy_from_slice(&packed_len.to_le_bytes());
            record[24..28].copy_from_slice(&len.to_le_bytes());
        } else {
            let (n, e) = (le16(bytes, lho + 26)?, le16(bytes, lho + 28)?);
            let mut end = lho.checked_add(30 + n + e)?.checked_add(csize)?;
            if flags & 8 != 0 {
                end += if bytes.get(end..end + 4)? == b"PK\x07\x08" {
                    16
                } else {
                    12
                };
            }
            out.extend_from_slice(bytes.get(lho..end)?);
        }
        record[42..46].copy_from_slice(&offset.to_le_bytes());
        directory.extend_from_slice(&record);
    }
    let dir_offset = u32::try_from(out.len()).ok()?;
    let total = u16::try_from(count).ok()?;
    out.extend_from_slice(&directory);
    out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&u32::try_from(directory.len()).ok()?.to_le_bytes());
    out.extend_from_slice(&dir_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    Some(out)
}

/// True for text that starts like an XML file and has an `<svg` element near
/// its start.
fn looks_like_svg(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(2048)];
    let start = head.iter().position(|b| !b.is_ascii_whitespace());
    start.is_some_and(|at| head[at] == b'<') && find(head, b"<svg", 0).is_some()
}

/// SVG: the `<metadata>` element and the editor's file names (`docname`,
/// `export-filename`) are overwritten with blanks of the same length.
fn strip_svg(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = bytes.to_vec();
    let mut from = 0;
    while let Some(start) = find(&out, b"<metadata", from) {
        // A self-closing `<metadata ... />` has no closing tag of its own.
        if let Some(gt) = find(&out, b">", start)
            && out[gt - 1] == b'/'
        {
            out[start..=gt].fill(b' ');
            from = gt + 1;
            continue;
        }
        let Some(end) = find(&out, b"</metadata>", start) else {
            break;
        };
        let end = end + b"</metadata>".len();
        out[start..end].fill(b' ');
        from = end;
    }
    for key in [
        &b"sodipodi:docname=\""[..],
        b"inkscape:export-filename=\"",
        b"sodipodi:docbase=\"",
    ] {
        let mut from = 0;
        while let Some(at) = find(&out, key, from) {
            let value = at + key.len();
            let Some(len) = out[value..].iter().take(4096).position(|&b| b == b'"') else {
                break;
            };
            out[value..value + len].fill(b' ');
            from = value + len;
        }
    }
    (out != bytes).then_some(out)
}

/// TIFF tags that say who made the file, with what, when and about what.
const TIFF_TAGS: &[u16] = &[
    269, 270, 271, 272, 285, 305, 306, 315, 316, 700, 33432, 33723, 34377,
    // Windows title, comment, author, keywords and subject.
    40091, 40092, 40093, 40094, 40095,
];
/// Tags that point to another directory: Exif, GPS and interoperability.
const TIFF_POINTERS: [u16; 3] = [34665, 34853, 40965];

/// TIFF: the values of `TIFF_TAGS`, and every value in the Exif and GPS
/// directories, are overwritten with zeros in place, so no offset moves and
/// the pixels are untouched. Raw camera files with a TIFF header get the same.
fn strip_tiff(bytes: &[u8]) -> Option<Vec<u8>> {
    let big = bytes.starts_with(b"MM");
    let u16_at = |at: usize| -> Option<usize> {
        let b: [u8; 2] = bytes.get(at..at + 2)?.try_into().ok()?;
        Some(usize::from(if big {
            u16::from_be_bytes(b)
        } else {
            u16::from_le_bytes(b)
        }))
    };
    let u32_at = |at: usize| -> Option<usize> {
        let b: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
        Some(
            (if big {
                u32::from_be_bytes(b)
            } else {
                u32::from_le_bytes(b)
            }) as usize,
        )
    };
    let mut out = bytes.to_vec();
    let mut todo = vec![(u32_at(4)?, false)];
    let mut seen = Vec::new();
    while let Some((ifd, blank_all)) = todo.pop() {
        if ifd == 0 || seen.len() >= 1024 || seen.contains(&ifd) {
            continue;
        }
        seen.push(ifd);
        let entries = u16_at(ifd)?;
        if entries > 1024 {
            return None;
        }
        for i in 0..entries {
            let at = ifd + 2 + 12 * i;
            let tag = u16::try_from(u16_at(at)?).ok()?;
            let kind = u16_at(at + 2)?;
            let count = u32_at(at + 4)?;
            let unit: usize = match kind {
                1 | 2 | 6 | 7 => 1,
                3 | 8 => 2,
                4 | 9 | 11 | 13 => 4,
                5 | 10 | 12 => 8,
                _ => return None,
            };
            let size = unit.checked_mul(count)?;
            if TIFF_POINTERS.contains(&tag) && matches!(kind, 4 | 13) && count == 1 {
                todo.push((u32_at(at + 8)?, true));
            }
            if blank_all || TIFF_TAGS.contains(&tag) {
                let start = if size <= 4 { at + 8 } else { u32_at(at + 8)? };
                let end = start.checked_add(size)?;
                if end > bytes.len() {
                    return None;
                }
                out[start..end].fill(0);
            }
        }
        if !blank_all {
            todo.push((u32_at(ifd + 2 + 12 * entries)?, false));
        }
    }
    (out != bytes).then_some(out)
}

/// The box types of an MP4 or QuickTime file that hold the maker's notes,
/// location and XMP: user data, a metadata box and a `uuid` box.
fn mp4_metadata(kind: &[u8]) -> bool {
    matches!(kind, b"udta" | b"meta" | b"uuid")
}

/// Walks the boxes in `bytes[from..to]` and renames the ones that hold
/// metadata to `free`, which every player skips; no size changes.
fn mp4_walk(out: &mut [u8], from: usize, to: usize, depth: u8) -> Option<()> {
    let mut at = from;
    while at + 8 <= to {
        let size = u32::from_be_bytes(out.get(at..at + 4)?.try_into().ok()?) as usize;
        let kind: [u8; 4] = out.get(at + 4..at + 8)?.try_into().ok()?;
        let end = match size {
            0 => to,
            1 => usize::try_from(u64::from_be_bytes(
                out.get(at + 8..at + 16)?.try_into().ok()?,
            ))
            .ok()?,
            n if n >= 8 => at.checked_add(n)?,
            _ => return None,
        };
        if end > to || end <= at {
            return None;
        }
        if mp4_metadata(&kind) && !(depth == 0 && &kind == b"meta") {
            out[at + 4..at + 8].copy_from_slice(b"free");
        } else if matches!(&kind, b"mvhd" | b"tkhd" | b"mdhd") {
            // Creation and modification times (4 bytes each, 8 in version 1).
            let width = if *out.get(at + 8)? == 1 { 16 } else { 8 };
            if at + 12 + width > end {
                return None;
            }
            out.get_mut(at + 12..at + 12 + width)?.fill(0);
        } else if matches!(&kind, b"moov" | b"trak" | b"mdia") && depth < 4 {
            mp4_walk(out, at + 8, end, depth + 1)?;
        }
        at = end;
    }
    Some(())
}

/// MP4, MOV and M4A: user data (location, maker, titles), metadata and `uuid`
/// boxes (XMP) become `free` boxes of the same size. HEIC and AVIF pictures,
/// which keep the picture itself in a `meta` box, are not touched.
fn strip_mp4(bytes: &[u8]) -> Option<Vec<u8>> {
    let brand = bytes.get(8..12)?;
    if matches!(
        brand,
        b"heic"
            | b"heix"
            | b"heim"
            | b"heis"
            | b"hevc"
            | b"hevx"
            | b"mif1"
            | b"msf1"
            | b"avif"
            | b"avis"
    ) {
        return strip_heif(bytes);
    }
    let mut out = bytes.to_vec();
    mp4_walk(&mut out, 0, bytes.len(), 0)?;
    (out != bytes).then_some(out)
}

fn be16(bytes: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as usize)
}

fn be32(bytes: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as usize)
}

/// A big-endian number of `width` bytes (0 to 8).
fn be_n(bytes: &[u8], at: usize, width: usize) -> Option<usize> {
    if width > 8 {
        return None;
    }
    let mut value = 0u64;
    for &b in bytes.get(at..at.checked_add(width)?)? {
        value = (value << 8) | u64::from(b);
    }
    usize::try_from(value).ok()
}

/// The child boxes of `bytes[from..to]` as (start, end, kind).
fn mp4_children(bytes: &[u8], from: usize, to: usize) -> Option<Vec<(usize, usize, [u8; 4])>> {
    let mut found = Vec::new();
    let mut at = from;
    while at + 8 <= to {
        let short = be32(bytes, at)?;
        let kind: [u8; 4] = bytes.get(at + 4..at + 8)?.try_into().ok()?;
        // A size of 1 means a 64-bit size follows the name (Apple writes the
        // `mdat` box that way).
        let (size, least) = if short == 1 {
            (
                usize::try_from(u64::from_be_bytes(
                    bytes.get(at + 8..at + 16)?.try_into().ok()?,
                ))
                .ok()?,
                16,
            )
        } else {
            (short, 8)
        };
        let end = if size == 0 { to } else { at.checked_add(size)? };
        if size != 0 && size < least || end > to {
            return None;
        }
        found.push((at, end, kind));
        at = end;
    }
    Some(found)
}

/// HEIC and AVIF: the items of type `Exif` and the XMP `mime` items (listed in
/// the `iinf` box, located by the `iloc` box) have their bytes zeroed, and
/// their type is renamed so that readers skip them. The picture items are not
/// touched.
fn strip_heif(bytes: &[u8]) -> Option<Vec<u8>> {
    let top = mp4_children(bytes, 0, bytes.len())?;
    let &(meta_at, meta_end, _) = top.iter().find(|child| &child.2 == b"meta")?;
    let inside = mp4_children(bytes, meta_at + 12, meta_end)?;
    let mut out = bytes.to_vec();
    // Which items hold metadata, and where their type is written.
    let mut targets: Vec<usize> = Vec::new();
    if let Some(&(iinf_at, iinf_end, _)) = inside.iter().find(|child| &child.2 == b"iinf") {
        let version = *bytes.get(iinf_at + 8)?;
        let first = iinf_at + 12 + if version == 0 { 2 } else { 4 };
        for (at, end, kind) in mp4_children(bytes, first, iinf_end)? {
            if &kind != b"infe" || *bytes.get(at + 8)? < 2 {
                continue;
            }
            let v = *bytes.get(at + 8)?;
            let (id, rest) = if v == 2 {
                (be16(bytes, at + 12)?, at + 14)
            } else {
                (be32(bytes, at + 12)?, at + 16)
            };
            let type_at = rest + 2;
            let item_type = bytes.get(type_at..type_at + 4)?;
            let xmp = item_type == b"mime" && {
                let name_at = type_at + 4;
                let name_len = bytes.get(name_at..end)?.iter().position(|&b| b == 0)?;
                bytes
                    .get(name_at + name_len + 1..end)?
                    .starts_with(b"application/rdf+xml")
            };
            if item_type == b"Exif" || xmp {
                targets.push(id);
                out[type_at..type_at + 4].copy_from_slice(b"zzzz");
            }
        }
    }
    if targets.is_empty() {
        return None;
    }
    let &(iloc_at, _, _) = inside.iter().find(|child| &child.2 == b"iloc")?;
    let version = *bytes.get(iloc_at + 8)?;
    if version > 2 {
        return None;
    }
    let sizes = *bytes.get(iloc_at + 12)?;
    let (offset_size, length_size) = (usize::from(sizes >> 4), usize::from(sizes & 15));
    let sizes = *bytes.get(iloc_at + 13)?;
    let base_size = usize::from(sizes >> 4);
    let index_size = if version == 0 {
        0
    } else {
        usize::from(sizes & 15)
    };
    let mut at = iloc_at + 14;
    let count = if version < 2 {
        let n = be16(bytes, at)?;
        at += 2;
        n
    } else {
        let n = be32(bytes, at)?;
        at += 4;
        n
    };
    for _ in 0..count.min(65535) {
        let id = if version < 2 {
            let n = be16(bytes, at)?;
            at += 2;
            n
        } else {
            let n = be32(bytes, at)?;
            at += 4;
            n
        };
        let mut method = 0;
        if version >= 1 {
            method = be16(bytes, at)? & 15;
            at += 2;
        }
        at += 2;
        let base = be_n(bytes, at, base_size)?;
        at += base_size;
        let extents = be16(bytes, at)?;
        at += 2;
        for _ in 0..extents {
            at += index_size;
            let offset = be_n(bytes, at, offset_size)?;
            at += offset_size;
            let length = be_n(bytes, at, length_size)?;
            at += length_size;
            if targets.contains(&id) && method == 0 {
                let start = base.checked_add(offset)?;
                out.get_mut(start..start.checked_add(length)?)?.fill(0);
            }
        }
    }
    (out != bytes).then_some(out)
}

/// True when the file starts like MPEG audio (a frame sync or an ID3 tag).
fn looks_like_mp3(bytes: &[u8]) -> bool {
    bytes.starts_with(b"ID3")
        || bytes.starts_with(&[0xFF]) && bytes.get(1).is_some_and(|b| b & 0xE0 == 0xE0)
}

/// MP3: the ID3v2 tag at the start (title, artist, comments, pictures) and the
/// 128-byte ID3v1 tag at the end: the first is overwritten with zeros (players
/// read them as padding, so the audio is found at the same place) and the
/// tags at the end are cut off.
fn strip_mp3(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = bytes.to_vec();
    if bytes.starts_with(b"ID3") {
        let size = bytes.get(6..10)?;
        if size.iter().any(|b| b & 0x80 != 0) {
            return None;
        }
        let body = size
            .iter()
            .fold(0usize, |sum, &b| (sum << 7) | usize::from(b));
        let footer = if bytes.get(5)? & 0x10 != 0 { 10 } else { 0 };
        let end = 10usize.checked_add(body)?.checked_add(footer)?;
        if end > bytes.len() {
            return None;
        }
        out[10..end].fill(0);
    }
    // The tags at the end (an APEv2 tag, then an ID3v1 tag after it) are cut
    // off: they are not audio, and a decoder reads a block of zeros there as
    // damaged data.
    let mut end = out.len();
    if end >= 128 && out[end - 128..].starts_with(b"TAG") {
        end -= 128;
    }
    // An APEv2 tag (often used by older players) ends with a 32-byte footer.
    if end >= 32 && out[end - 32..end - 24] == *b"APETAGEX" {
        let size = le32(&out, end - 20)?;
        let header = if le32(&out, end - 12)? & 0x8000_0000 != 0 {
            32
        } else {
            0
        };
        let start = end.checked_sub(size)?.checked_sub(header)?;
        if !bytes.starts_with(b"ID3") || start > 10 {
            end = start;
        }
    }
    out.truncate(end);
    (out != bytes).then_some(out)
}

/// AIFF and AIFC: the name, author, copyright, annotation, comment and ID3
/// chunks become `FLLR` filler chunks of the same size.
fn strip_aiff(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = bytes.to_vec();
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let kind: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
        let size = u32::from_be_bytes(bytes.get(at + 4..at + 8)?.try_into().ok()?) as usize;
        let body = at + 8;
        let end = body.checked_add(size)?;
        if end > bytes.len() {
            return None;
        }
        if matches!(
            &kind,
            b"NAME" | b"AUTH" | b"(c) " | b"ANNO" | b"COMT" | b"ID3 " | b"id3 "
        ) {
            out[at..at + 4].copy_from_slice(b"FLLR");
            out[body..end].fill(0);
        }
        at = end + (size & 1);
    }
    (out != bytes).then_some(out)
}

/// gzip: the modification time and the original file name (and comment) in
/// the header are zeroed; the compressed data is not touched.
fn strip_gzip(bytes: &[u8]) -> Option<Vec<u8>> {
    if let Some(packed) = strip_tar_gz(bytes) {
        return Some(packed);
    }
    if let Some(joined) = strip_gzip_members(bytes) {
        return Some(joined);
    }
    let flags = *bytes.get(3)?;
    if flags & 2 != 0 {
        // A header checksum would need to be written again.
        return None;
    }
    // The name and the comment end at their first zero byte, so they cannot
    // be blanked in place: they are left out and their flags cleared.
    let mut out = bytes.get(..10)?.to_vec();
    out[3] = flags & !(8 | 16);
    out[4..8].fill(0);
    let mut at = 10;
    if flags & 4 != 0 {
        let end = at + 2 + le16(bytes, at)?;
        out.extend_from_slice(bytes.get(at..end)?);
        at = end;
    }
    for flag in [8, 16] {
        if flags & flag != 0 {
            let len = bytes.get(at..)?.iter().position(|&b| b == 0)?;
            at += len + 1;
        }
    }
    out.extend_from_slice(bytes.get(at..)?);
    (out != bytes).then_some(out)
}

/// A gzip file of several members (made by `cat a.gz b.gz`) keeps a name in
/// each one, and only the first can be cut out in place. Such a file is
/// inflated (up to 64 MB) and packed again as one member without a name.
fn strip_gzip_members(bytes: &[u8]) -> Option<Vec<u8>> {
    use std::io::{Read, Write};
    const LIMIT: u64 = 64 * 1024 * 1024;
    let mut rest = bytes;
    let mut first = Vec::new();
    flate2::bufread::GzDecoder::new(&mut rest)
        .take(LIMIT + 1)
        .read_to_end(&mut first)
        .ok()?;
    if rest.is_empty() {
        return None;
    }
    let mut all = Vec::new();
    flate2::read::MultiGzDecoder::new(bytes)
        .take(LIMIT + 1)
        .read_to_end(&mut all)
        .ok()?;
    if all.len() as u64 > LIMIT {
        return None;
    }
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&all).ok()?;
    encoder.finish().ok()
}

/// A `.tar.gz`: when the stream inflates (up to 64 MB) to a tar archive, the
/// archive is cleaned like any tar and packed again without a name or time.
fn strip_tar_gz(bytes: &[u8]) -> Option<Vec<u8>> {
    use std::io::{Read, Write};
    const LIMIT: u64 = 64 * 1024 * 1024;
    let mut inner = Vec::new();
    flate2::read::MultiGzDecoder::new(bytes)
        .take(LIMIT + 1)
        .read_to_end(&mut inner)
        .ok()?;
    if inner.len() as u64 > LIMIT || !looks_like_tar(&inner) {
        return None;
    }
    let cleaned = strip_tar(&inner)?;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&cleaned).ok()?;
    encoder.finish().ok()
}

/// The values of the extended (pax) records that name an owner or a time are
/// overwritten with zeros in place; the record lengths stay.
fn tar_pax_clean(body: &mut [u8]) -> Option<()> {
    let mut at = 0;
    while at < body.len() {
        let space = body.get(at..)?.iter().position(|&b| b == b' ')?;
        let length: usize = std::str::from_utf8(&body[at..at + space])
            .ok()?
            .parse()
            .ok()?;
        let end = at.checked_add(length)?;
        if length <= space + 1 || end > body.len() || body[end - 1] != b'\n' {
            return None;
        }
        let record = &mut body[at + space + 1..end - 1];
        if let Some(eq) = record.iter().position(|&b| b == b'=') {
            let numbers = matches!(
                &record[..eq],
                b"uid" | b"gid" | b"mtime" | b"atime" | b"ctime"
            );
            // Owner names, and extended attributes (macOS records where a
            // file came from) and the creation time.
            let names = matches!(
                &record[..eq],
                b"uname" | b"gname" | b"LIBARCHIVE.creationtime"
            ) || record[..eq].starts_with(b"SCHILY.xattr.")
                || record[..eq].starts_with(b"LIBARCHIVE.xattr.");
            for byte in &mut record[eq + 1..] {
                if names || numbers && byte.is_ascii_digit() {
                    *byte = b'0';
                }
            }
        }
        at = end;
    }
    Some(())
}

/// The octal number in a tar header field.
fn tar_octal(field: &[u8]) -> Option<usize> {
    let text = std::str::from_utf8(field).ok()?;
    let text = text.trim_matches(|c: char| c == '\0' || c == ' ');
    if text.is_empty() {
        return Some(0);
    }
    usize::from_str_radix(text, 8).ok()
}

/// The checksum of a tar header: the sum of its bytes with the checksum field
/// counted as spaces.
fn tar_checksum(header: &[u8]) -> usize {
    header
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                32
            } else {
                usize::from(b)
            }
        })
        .sum()
}

fn looks_like_tar(bytes: &[u8]) -> bool {
    bytes.len() >= 512
        && bytes[257..262] == *b"ustar"
        && tar_octal(&bytes[148..156]) == Some(tar_checksum(&bytes[..512]))
}

/// tar: in every header the owner numbers and names and the modification time
/// are zeroed and the checksum is written again; so are the owner and time
/// values in extended (pax) records, which macOS and GNU tar write.
fn strip_tar(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = bytes.to_vec();
    let mut at = 0;
    while at + 512 <= bytes.len() {
        let header = &bytes[at..at + 512];
        if header.iter().all(|&b| b == 0) {
            break;
        }
        if tar_octal(&header[148..156]) != Some(tar_checksum(header)) {
            return None;
        }
        if header[124] & 0x80 != 0 {
            return None;
        }
        let size = tar_octal(&header[124..136])?;
        if matches!(header[156], b'x' | b'g') {
            let start = at.checked_add(512)?;
            tar_pax_clean(out.get_mut(start..start.checked_add(size)?)?)?;
        }
        let block = &mut out[at..at + 512];
        block[108..116].copy_from_slice(b"0000000\x00");
        block[116..124].copy_from_slice(b"0000000\x00");
        block[136..148].copy_from_slice(b"00000000000\0");
        block[265..329].fill(0);
        let sum = format!("{:06o}\0 ", tar_checksum(block));
        block[148..156].copy_from_slice(sum.as_bytes());
        at = at
            .checked_add(512)?
            .checked_add(size.checked_add(511)? / 512 * 512)?;
    }
    (out != bytes).then_some(out)
}

/// WAV and AVI: the `LIST`/`INFO` chunk (title, artist, software, dates) and
/// the broadcast, XML, XMP and ID3 chunks become `JUNK` chunks of the same
/// size, which every player skips.
fn strip_riff(bytes: &[u8]) -> Option<Vec<u8>> {
    let declared = le32(bytes, 4)?;
    let end = declared.checked_add(8)?.min(bytes.len());
    let mut out = bytes.to_vec();
    let mut at = 12;
    while at + 8 <= end {
        let kind: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
        let size = le32(bytes, at + 4)?;
        let body = at + 8;
        let next = body.checked_add(size)?.checked_add(size & 1)?;
        if body.checked_add(size)? > end {
            return None;
        }
        let list_info = &kind == b"LIST" && bytes.get(body..body + 4) == Some(b"INFO");
        if list_info
            || matches!(
                &kind,
                b"bext" | b"iXML" | b"XMP " | b"_PMX" | b"id3 " | b"ID3 "
            )
        {
            out[at..at + 4].copy_from_slice(b"JUNK");
            out[body..body + size].fill(0);
        }
        at = next;
    }
    (out != bytes).then_some(out)
}

/// FLAC: the comment (title, artist), picture, application, cue sheet and
/// seek-less extra blocks become padding blocks of the same size.
fn strip_flac(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = bytes.to_vec();
    let mut at = 4;
    loop {
        let head = *bytes.get(at)?;
        let size = (usize::from(*bytes.get(at + 1)?) << 16)
            | (usize::from(*bytes.get(at + 2)?) << 8)
            | usize::from(*bytes.get(at + 3)?);
        let body = at + 4;
        let end = body.checked_add(size)?;
        if end > bytes.len() {
            return None;
        }
        if matches!(head & 0x7F, 2 | 4 | 5 | 6) {
            out[at] = (head & 0x80) | 1;
            out[body..end].fill(0);
        }
        if head & 0x80 != 0 {
            break;
        }
        at = end;
    }
    (out != bytes).then_some(out)
}

/// RTF: the text of the `{\info ...}` group (title, author, dates) and of the
/// `{\*\userprops ...}` group is replaced by spaces.
fn strip_rtf(bytes: &[u8]) -> Option<Vec<u8>> {
    // `\bin` followed by a number starts raw data whose bytes could look like
    // braces; Word's own `\binfsxn` and `\binsxn` are other control words.
    let mut from = 0;
    while let Some(at) = find(bytes, b"\\bin", from) {
        from = at + 4;
        if !bytes.get(from).is_some_and(|b| b.is_ascii_alphabetic()) {
            return None;
        }
    }
    let mut out = bytes.to_vec();
    for tag in [
        &b"{\\info"[..],
        b"{\\*\\userprops",
        // The authors of tracked changes and of comments.
        b"{\\*\\revtbl",
        b"{\\*\\atnauthor",
    ] {
        let mut from = 0;
        while let Some(start) = find(bytes, tag, from) {
            let mut depth = 1usize;
            let mut at = start + tag.len();
            let first = at;
            while depth > 0 {
                match *bytes.get(at)? {
                    b'\\' => at += 1,
                    b'{' => depth += 1,
                    b'}' => depth -= 1,
                    _ => {}
                }
                at += 1;
            }
            let close = at - 1;
            for byte in &mut out[first..close] {
                if !matches!(*byte, b'\r' | b'\n') {
                    *byte = b' ';
                }
            }
            from = at;
        }
    }
    (out != bytes).then_some(out)
}

/// The checksum an Ogg page carries (CRC-32, polynomial 0x04C11DB7, no
/// reflection, starting at zero), computed with the checksum field as zeros.
fn ogg_crc(page: &[u8]) -> u32 {
    let mut crc = 0u32;
    for (i, &byte) in page.iter().enumerate() {
        let byte = if (22..26).contains(&i) { 0 } else { byte };
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Ogg Vorbis and Opus: the comment packet (title, artist, comments, pictures)
/// is emptied (also when it runs over several pages, like a big picture), and
/// every page checksum is written again. The vendor string goes too.
fn strip_ogg(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = bytes.to_vec();
    let mut at = 0;
    let mut pending: Option<bool> = None;
    // Streams whose comment packet has no name of its own: Speex (the first
    // packet after the header) and Ogg FLAC (a metadata block of type 4).
    let (mut speex_next, mut ogg_flac) = (false, false);
    while at + 27 <= bytes.len() {
        if bytes.get(at..at + 4)? != b"OggS" {
            return None;
        }
        let segments = usize::from(*bytes.get(at + 26)?);
        let table = bytes.get(at + 27..at + 27 + segments)?;
        let body = at + 27 + segments;
        let size: usize = table.iter().map(|&n| usize::from(n)).sum();
        let end = body.checked_add(size)?;
        if end > bytes.len() {
            return None;
        }
        let mut first = 0usize;
        let mut done = false;
        for &n in table {
            first += usize::from(n);
            if n < 255 {
                done = true;
                break;
            }
        }
        let starts_here = bytes[at + 5] & 1 == 0;
        let packet = &bytes[body..body + first];
        let beginning = bytes[at + 5] & 2 != 0;
        if beginning && packet.starts_with(b"Speex   ") {
            speex_next = true;
        } else if beginning && packet.starts_with(b"\x7fFLAC") {
            ogg_flac = true;
        }
        if let Some(vorbis) = pending {
            // The rest of a comment packet that began on an earlier page.
            if starts_here {
                return None;
            }
            out[body..body + first].fill(0);
            if done {
                pending = None;
                let _ = vorbis;
            }
            let crc = ogg_crc(&out[at..end]).to_le_bytes();
            out[at + 22..at + 26].copy_from_slice(&crc);
        } else if starts_here && ogg_flac && !beginning && first >= 4 && packet[0] & 0x7F == 4 {
            // A FLAC comment block becomes a padding block of the same size.
            out[body] = (packet[0] & 0x80) | 1;
            out[body + 4..body + first].fill(0);
            if !done {
                pending = Some(false);
            }
            let crc = ogg_crc(&out[at..end]).to_le_bytes();
            out[at + 22..at + 26].copy_from_slice(&crc);
        } else if starts_here {
            let speex = speex_next && !beginning;
            if !beginning {
                speex_next = false;
            }
            let (head, vorbis) = if packet.starts_with(b"\x03vorbis") {
                (7, true)
            } else if packet.starts_with(b"\x81theora") {
                (7, false)
            } else if packet.starts_with(b"OpusTags") {
                (8, false)
            } else if speex {
                (0, false)
            } else {
                (usize::MAX, false)
            };
            let head = if head == usize::MAX { 0 } else { head };
            let known = head > 0 || speex;
            if known {
                let vendor = le32(packet, head)?;
                let count_at = head.checked_add(4)?.checked_add(vendor)?;
                if done && count_at.checked_add(4)?.checked_add(1)? > packet.len() {
                    return None;
                }
                if packet.len() < head + 9 {
                    return None;
                }
                out[body + head..body + first].fill(0);
                if vorbis {
                    // No vendor, no comments, then the framing bit.
                    out[body + head + 8] = 1;
                }
                if !done {
                    pending = Some(vorbis);
                }
                let crc = ogg_crc(&out[at..end]).to_le_bytes();
                out[at + 22..at + 26].copy_from_slice(&crc);
            }
        }
        at = end;
    }
    if pending.is_some() {
        return None;
    }
    (out != bytes).then_some(out)
}

/// An EBML element id at `at`: the id (with its length marker) and its length.
fn ebml_id(bytes: &[u8], at: usize) -> Option<(u32, usize)> {
    let first = *bytes.get(at)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 4 {
        return None;
    }
    let mut id = 0u32;
    for &b in bytes.get(at..at + len)? {
        id = (id << 8) | u32::from(b);
    }
    Some((id, len))
}

/// An EBML size at `at`: the value (`None` when unknown) and its length.
fn ebml_size(bytes: &[u8], at: usize) -> Option<(Option<usize>, usize)> {
    let first = *bytes.get(at)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    let mut value = u64::from(first) & (0xFF >> len);
    let mut all_ones = value == (0xFF >> len);
    for &b in bytes.get(at + 1..at + len)? {
        value = (value << 8) | u64::from(b);
        all_ones &= b == 0xFF;
    }
    Some((
        if all_ones {
            None
        } else {
            Some(usize::try_from(value).ok()?)
        },
        len,
    ))
}

/// Matroska and WebM: the `Tags` element (titles, artists, comments) becomes a
/// `Void` element of the same total size, and the segment title is zeroed.
/// The writing program and the dates stay (they describe the file, not the
/// person), and the seek index may still point at the old place of the tags,
/// which players read as an empty element.
fn strip_matroska(bytes: &[u8]) -> Option<Vec<u8>> {
    const SEGMENT: u32 = 0x1853_8067;
    const INFO: u32 = 0x1549_A966;
    const TAGS: u32 = 0x1254_C367;
    const TITLE: u32 = 0x7BA9;
    const DATE: u32 = 0x4461;
    let mut out = bytes.to_vec();
    let mut at = 0;
    // Top level: the EBML header, then the segment.
    while at < bytes.len() {
        let (id, id_len) = ebml_id(bytes, at)?;
        let (size, size_len) = ebml_size(bytes, at + id_len)?;
        let body = at + id_len + size_len;
        let end = match size {
            Some(n) => body.checked_add(n)?,
            None => bytes.len(),
        };
        if end > bytes.len() {
            return None;
        }
        if id == SEGMENT {
            let mut child = body;
            while child < end {
                let (id, id_len) = ebml_id(bytes, child)?;
                let (size, size_len) = ebml_size(bytes, child + id_len)?;
                let data = child + id_len + size_len;
                let Some(size) = size else {
                    break;
                };
                let next = data.checked_add(size)?;
                if next > end {
                    return None;
                }
                if id == TAGS {
                    let total = next - child;
                    let width = (size_len + 3).min(8);
                    let inner = total.checked_sub(1 + width)?;
                    if inner >= 1 << (7 * width).min(56) {
                        return None;
                    }
                    out[child] = 0xEC;
                    let marker = 0x80u8 >> (width - 1);
                    for i in 0..width {
                        let shift = 8 * (width - 1 - i);
                        let part = (inner >> shift) as u8;
                        out[child + 1 + i] = if i == 0 { marker | part } else { part };
                    }
                    out[child + 1 + width..next].fill(0);
                } else if id == INFO {
                    let mut at = data;
                    while at < next {
                        let (id, id_len) = ebml_id(bytes, at)?;
                        let (size, size_len) = ebml_size(bytes, at + id_len)?;
                        let start = at + id_len + size_len;
                        let stop = start.checked_add(size?)?;
                        if stop > next {
                            return None;
                        }
                        if id == TITLE || id == DATE {
                            out[start..stop].fill(0);
                        }
                        at = stop;
                    }
                }
                child = next;
            }
        }
        at = end;
    }
    (out != bytes).then_some(out)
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
    // Find the turn first: the header flag for EXIF depends on it.
    let mut turn = None;
    let mut scan = 12;
    while scan + 8 <= end {
        let length = u32::from_le_bytes(bytes.get(scan + 4..scan + 8)?.try_into().ok()?) as usize;
        let chunk_end = scan.checked_add(8)?.checked_add(length)?;
        if bytes.get(scan..scan + 4)? == b"EXIF" {
            turn = chunk_orientation(bytes.get(scan + 8..chunk_end)?);
        }
        scan = chunk_end.checked_add(length % 2)?;
    }
    while at < end {
        let kind = bytes.get(at..at + 4)?;
        let length = u32::from_le_bytes(bytes.get(at + 4..at + 8)?.try_into().ok()?) as usize;
        let chunk_end = at.checked_add(8)?.checked_add(length)?;
        let padded = chunk_end.checked_add(length % 2)?;
        if padded > end {
            return None;
        }
        match kind {
            b"EXIF" => {
                if let Some(turn) = turn {
                    let tiff = exif_tiff_with_only_orientation(turn);
                    out.extend_from_slice(b"EXIF");
                    out.extend_from_slice(&(tiff.len() as u32).to_le_bytes());
                    out.extend_from_slice(&tiff);
                }
            }
            b"XMP " | b"C2PA" => {}
            b"VP8X" if length >= 10 => {
                let mut chunk = bytes[at..padded].to_vec();
                chunk[8] &= if turn.is_some() { !0x04 } else { !0x0C };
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
            out.extend(segment(0xE2, b"MPF\0other pictures"));
            out.extend(segment(0xE0, b"JFXX\0\x10thumbnail picture"));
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
        out.extend(chunk(b"pHYs", &[0; 9]));
        if with_metadata {
            out.extend(chunk(b"tEXt", b"Author\0Someone"));
            out.extend(chunk(b"prVW", b"tool preview"));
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
    fn a_png_and_a_webp_keep_only_the_turn_of_the_picture() {
        // A big-endian EXIF block with the turn 6 and a long list of other notes.
        let mut tiff = exif_tiff_with_only_orientation(6);
        tiff.extend_from_slice(b"GPS 51.5N Canon");
        let mut file = PNG_SIGNATURE.to_vec();
        file.extend(chunk(b"IHDR", &[0; 13]));
        file.extend(chunk(b"eXIf", &tiff));
        file.extend(chunk(b"IDAT", b"pixels"));
        file.extend(chunk(b"IEND", b""));
        let after = strip(&file).unwrap();
        assert!(!String::from_utf8_lossy(&after).contains("GPS"));
        let at = find(&after, b"eXIf", 0).unwrap();
        assert_eq!(
            u32::from_be_bytes(after[at - 4..at].try_into().unwrap()),
            26
        );
        assert_eq!(exif_orientation(&after[at + 4..at + 30]), Some(6));
        let crc = u32::from_be_bytes(after[at + 30..at + 34].try_into().unwrap());
        assert_eq!(crc, crc32(&after[at..at + 30]));
        // Upright pictures need no record at all.
        let mut upright = tiff.clone();
        upright[18..20].copy_from_slice(&1u16.to_be_bytes());
        let mut file = PNG_SIGNATURE.to_vec();
        file.extend(chunk(b"IHDR", &[0; 13]));
        file.extend(chunk(b"eXIf", &upright));
        file.extend(chunk(b"IEND", b""));
        assert!(find(&strip(&file).unwrap(), b"eXIf", 0).is_none());

        // WebP: the EXIF chunk is rewritten (with the prefix some writers add)
        // and the header keeps its EXIF flag.
        let mut prefixed = b"Exif\0\0".to_vec();
        prefixed.extend_from_slice(&tiff);
        let mut vp8x = vec![0x08 | 0x04; 1];
        vp8x.extend_from_slice(&[0; 9]);
        let mut body = b"WEBP".to_vec();
        body.extend(riff_chunk(b"VP8X", &vp8x));
        body.extend(riff_chunk(b"VP8 ", b"pixels"));
        body.extend(riff_chunk(b"EXIF", &prefixed));
        let mut webp = b"RIFF".to_vec();
        webp.extend_from_slice(&(body.len() as u32).to_le_bytes());
        webp.extend(body);
        let after = strip(&webp).unwrap();
        assert!(!String::from_utf8_lossy(&after).contains("GPS"));
        let at = find(&after, b"EXIF", 0).unwrap();
        assert_eq!(exif_orientation(&after[at + 8..at + 34]), Some(6));
        assert_eq!(after[20], 0x08, "EXIF flag stays, XMP flag goes");
        assert_eq!(
            u32::from_le_bytes(after[4..8].try_into().unwrap()) as usize,
            after.len() - 8
        );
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
    fn a_pdf_author_kept_in_its_own_object_is_blanked_too() {
        let pdf = b"%PDF-1.5\n1 0 obj\n<< /Author 7 0 R /Producer 8 1 R >>\nendobj\n7 0 obj\n(Jane Doe)\nendobj\n8 1 obj\n<4A616E65>\nendobj\n%%EOF\n".to_vec();
        let after = strip(&pdf).unwrap();
        assert_eq!(after.len(), pdf.len());
        let text = String::from_utf8_lossy(&after);
        assert!(!text.contains("Jane") && !text.contains("4A616E65"));
        assert!(text.contains("7 0 obj\n(        )") && text.contains("endobj\n%%EOF"));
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

    #[test]
    fn office_comment_authors_and_thumbnails_are_removed() {
        use std::io::{Read, Write};
        use zip::write::SimpleFileOptions;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let deflated = SimpleFileOptions::default();
        let stored =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        let files: [(&str, &[u8], SimpleFileOptions); 6] = [
            ("[Content_Types].xml", b"<Types/>", stored),
            (
                "word/document.xml",
                b"<w:document><w:ins w:id=\"1\" w:author=\"Jane Doe\" w:date=\"2024\">new</w:ins></w:document>",
                deflated,
            ),
            (
                "word/comments.xml",
                b"<w:comments><w:comment w:author='Jane Doe' w:initials=\"JD\">Note</w:comment></w:comments>",
                stored,
            ),
            (
                "xl/comments1.xml",
                b"<comments><authors><author>Jane Doe</author></authors></comments>",
                deflated,
            ),
            ("docProps/thumbnail.jpeg", b"\xFF\xD8 a picture of page one", stored),
            ("docProps/core.xml", b"<cp:coreProperties/>", stored),
        ];
        for (name, data, options) in files {
            zip.start_file(name, options).unwrap();
            zip.write_all(data).unwrap();
        }
        let after = strip(&zip.finish().unwrap().into_inner()).unwrap();
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(after)).unwrap();
        let mut read = |name: &str| {
            let mut text = Vec::new();
            archive
                .by_name(name)
                .unwrap()
                .read_to_end(&mut text)
                .unwrap();
            String::from_utf8(text).unwrap()
        };
        let document = read("word/document.xml");
        assert!(
            !document.contains("Jane")
                && document.contains("w:date=\"2024\"")
                && document.contains(">new<")
        );
        let comments = read("word/comments.xml");
        assert!(
            !comments.contains("Jane") && !comments.contains("JD") && comments.contains("Note")
        );
        assert_eq!(
            read("xl/comments1.xml"),
            "<comments><authors><author></author></authors></comments>"
        );
        assert_eq!(read("docProps/thumbnail.jpeg"), "");
    }

    #[test]
    fn a_gzip_with_several_members_loses_every_name() {
        use std::io::{Read, Write};
        let member = |name: &str, text: &[u8]| {
            let mut encoder = flate2::GzBuilder::new()
                .filename(name)
                .write(Vec::new(), flate2::Compression::default());
            encoder.write_all(text).unwrap();
            encoder.finish().unwrap()
        };
        let mut file = member("first-secret.txt", b"one ");
        file.extend(member("second-secret.txt", b"two"));
        let after = strip(&file).unwrap();
        assert!(find(&after, b"secret", 0).is_none());
        let mut text = String::new();
        flate2::read::MultiGzDecoder::new(&after[..])
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "one two");
    }

    #[test]
    fn an_office_document_keeps_its_content_and_loses_its_properties() {
        use std::io::{Read, Write};
        use zip::write::SimpleFileOptions;
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, data) in [
            ("[Content_Types].xml", &b"<Types/>"[..]),
            (
                "docProps/core.xml",
                b"<cp:coreProperties><dc:creator>Jane Doe</dc:creator></cp:coreProperties>",
            ),
            (
                "docProps/app.xml",
                b"<Properties><Company>Acme</Company></Properties>",
            ),
            ("word/document.xml", b"<w:document>Hello</w:document>"),
        ] {
            zip.start_file(name, options).unwrap();
            zip.write_all(data).unwrap();
        }
        let original = zip.finish().unwrap().into_inner();
        let after = strip(&original).unwrap();
        assert!(!String::from_utf8_lossy(&after).contains("Jane Doe"));
        assert!(!String::from_utf8_lossy(&after).contains("Acme"));
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(after.clone())).unwrap();
        assert_eq!(archive.len(), 4);
        let mut text = String::new();
        archive
            .by_name("word/document.xml")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "<w:document>Hello</w:document>");
        text.clear();
        archive
            .by_name("docProps/core.xml")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert!(text.contains("coreProperties") && !text.contains("creator"));
        assert!(
            strip(&after).is_none(),
            "a second run finds nothing more to change"
        );
        // A zip that is not an Office document is left alone.
        let mut plain = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        plain.start_file("docProps/core.xml", options).unwrap();
        plain.write_all(b"<x>secret</x>").unwrap();
        assert!(strip(&plain.finish().unwrap().into_inner()).is_none());
        // A cut file is left alone.
        assert!(strip(&original[..original.len() - 10]).is_none());
    }

    #[test]
    fn an_svg_loses_its_metadata_element_and_editor_file_names() {
        let svg = b"<?xml version=\"1.0\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\" sodipodi:docname=\"/home/jane/secret-plan.svg\"><metadata><rdf:RDF><dc:creator>Jane</dc:creator></rdf:RDF></metadata><rect width=\"4\" height=\"4\"/></svg>".to_vec();
        let after = strip(&svg).unwrap();
        assert_eq!(after.len(), svg.len());
        let text = String::from_utf8_lossy(&after);
        assert!(!text.contains("Jane") && !text.contains("secret-plan"));
        assert!(text.contains("<rect width=\"4\" height=\"4\"/>") && text.ends_with("</svg>"));
        assert!(strip(&after).is_none());
        assert!(strip(b"<html><body>no picture</body></html>").is_none());
    }

    #[test]
    fn a_tiff_loses_make_dates_and_the_exif_and_gps_values_but_keeps_its_size() {
        fn entry(tag: u16, kind: u16, count: u32, value: u32) -> Vec<u8> {
            let mut e = tag.to_le_bytes().to_vec();
            e.extend(kind.to_le_bytes());
            e.extend(count.to_le_bytes());
            e.extend(value.to_le_bytes());
            e
        }
        // Header (8) | IFD0 at 8: 3 entries (2+36+4=42) | make at 50 | exif IFD at 56
        let mut tiff = b"II*\0".to_vec();
        tiff.extend(8u32.to_le_bytes());
        tiff.extend(3u16.to_le_bytes());
        tiff.extend(entry(256, 3, 1, 640));
        tiff.extend(entry(271, 2, 6, 50));
        tiff.extend(entry(34665, 4, 1, 56));
        tiff.extend(0u32.to_le_bytes());
        tiff.extend(b"Canon\0");
        assert_eq!(tiff.len(), 56);
        tiff.extend(1u16.to_le_bytes());
        tiff.extend(entry(36867, 2, 8, 74));
        tiff.extend(0u32.to_le_bytes());
        tiff.extend(b"2024:01\0");
        let after = strip(&tiff).unwrap();
        assert_eq!(after.len(), tiff.len());
        let text = String::from_utf8_lossy(&after);
        assert!(!text.contains("Canon") && !text.contains("2024"));
        assert_eq!(&after[..8], &tiff[..8]);
        assert_eq!(
            &after[10..22],
            &tiff[10..22],
            "the width entry is untouched"
        );
        assert!(strip(&after).is_none());
        assert!(strip(&tiff[..30]).is_none(), "a cut file is left alone");
    }

    #[test]
    fn an_mp4_keeps_its_size_and_loses_user_data_and_xmp() {
        fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
            out
        }
        let mut moov = boxed(b"mvhd", &[0; 20]);
        moov.extend(boxed(b"udta", b"\xA9xyz+51.5-000.1/"));
        moov.extend(boxed(b"trak", &boxed(b"udta", b"camera")));
        let mut file = boxed(b"ftyp", b"isom\0\0\0\0isom");
        file.extend(boxed(b"moov", &moov));
        file.extend(boxed(b"uuid", b"XMP packet"));
        file.extend(boxed(b"mdat", b"video data"));
        let after = strip(&file).unwrap();
        assert_eq!(after.len(), file.len());
        let text = String::from_utf8_lossy(&after);
        assert!(!text.contains("udta") && !text.contains("uuid"));
        assert!(text.contains("mvhd") && text.contains("mdat") && text.contains("video data"));
        assert!(strip(&after).is_none());
        // A HEIC picture keeps its meta box.
        let mut heic = boxed(b"ftyp", b"heic\0\0\0\0mif1");
        heic.extend(boxed(b"meta", b"picture items"));
        assert!(strip(&heic).is_none());
        // A cut file is left alone.
        assert!(strip(&file[..file.len() - 3]).is_none());
    }

    #[test]
    fn an_mp3_loses_its_id3_tags_and_keeps_the_audio_where_it_was() {
        let mut mp3 =
            b"ID3\x03\x00\x00\x00\x00\x00\x14TIT2\x00\x00\x00\x0A\x00\x00\x00Secret".to_vec();
        mp3.resize(30, 0);
        mp3.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00, 1, 2, 3, 4, 5]);
        mp3.resize(mp3.len() + 100, 7);
        let mut v1 = b"TAG".to_vec();
        v1.extend_from_slice(b"Name of the artist");
        v1.resize(128, 0);
        mp3.extend(v1);
        let after = strip(&mp3).unwrap();
        assert_eq!(after.len(), mp3.len() - 128, "the ID3v1 tag is cut off");
        assert!(!String::from_utf8_lossy(&after).contains("Secret"));
        assert!(!String::from_utf8_lossy(&after).contains("artist"));
        assert_eq!(
            &after[..10],
            &mp3[..10],
            "the ID3 header stays, its body is padding"
        );
        assert_eq!(&after[30..39], &mp3[30..39], "the audio is where it was");
        assert!(strip(&after).is_none());
        assert!(
            strip(b"ID3\\x03\\x00\\x00\\x7F\\x7F\\x7F\\x7F").is_none(),
            "a tag longer than the file"
        );
    }

    fn wav() -> Vec<u8> {
        let mut info = b"INFO".to_vec();
        info.extend_from_slice(b"IART\x06\0\0\0Sender");
        let mut body = b"WAVE".to_vec();
        body.extend_from_slice(b"fmt \x04\0\0\0abcd");
        body.extend_from_slice(b"LIST");
        body.extend_from_slice(&(info.len() as u32).to_le_bytes());
        body.extend(info);
        body.extend_from_slice(b"data\x04\0\0\0wxyz");
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend(body);
        out
    }

    fn flac() -> Vec<u8> {
        let mut out = b"fLaC".to_vec();
        out.extend_from_slice(&[0, 0, 0, 4, 1, 2, 3, 4]);
        out.extend_from_slice(&[4, 0, 0, 6]);
        out.extend_from_slice(b"Sender");
        out.extend_from_slice(&[0x81, 0, 0, 2, 0, 0]);
        out.extend_from_slice(b"audio frames");
        out
    }

    fn rtf() -> Vec<u8> {
        b"{\\rtf1\\ansi{\\info{\\author Sender}{\\title \\{x\\}}}Hello {\\b world}}".to_vec()
    }

    #[test]
    fn wav_flac_and_rtf_lose_their_tags_and_keep_the_content() {
        let wav = wav();
        let after = strip(&wav).unwrap();
        assert_eq!(after.len(), wav.len());
        assert!(!String::from_utf8_lossy(&after).contains("Sender"));
        assert!(after.ends_with(b"wxyz"));
        assert!(strip(&after).is_none());
        let flac = flac();
        let after = strip(&flac).unwrap();
        assert_eq!(after.len(), flac.len());
        assert!(!String::from_utf8_lossy(&after).contains("Sender"));
        assert_eq!(after[12], 1, "the comment block is now padding");
        assert!(after.ends_with(b"audio frames"));
        assert!(strip(&after).is_none());
        let rtf = rtf();
        let after = strip(&rtf).unwrap();
        assert_eq!(after.len(), rtf.len());
        let text = String::from_utf8_lossy(&after);
        assert!(!text.contains("Sender") && !text.contains("title"));
        assert!(text.contains("Hello {\\b world}"));
        assert!(strip(&after).is_none());
        let mut with_bin = rtf.clone();
        with_bin.extend_from_slice(b"\\bin3 {}}");
        assert!(strip(&with_bin).is_none());
    }

    fn ogg() -> Vec<u8> {
        let mut comment = b"OpusTags".to_vec();
        comment.extend_from_slice(&1u32.to_le_bytes());
        comment.push(b'v');
        comment.extend_from_slice(&0u32.to_le_bytes());
        let mut file = ogg_page(0, &[b"OpusHead1234"]);
        file.extend(ogg_page(1, &[&comment]));
        file
    }

    fn ogg_page(sequence: u32, packets: &[&[u8]]) -> Vec<u8> {
        let mut table = Vec::new();
        for packet in packets {
            let mut left = packet.len();
            while left >= 255 {
                table.push(255);
                left -= 255;
            }
            table.push(left as u8);
        }
        let mut page = b"OggS\0".to_vec();
        page.push(if sequence == 0 { 2 } else { 0 });
        page.extend_from_slice(&[0; 8]);
        page.extend_from_slice(&7u32.to_le_bytes());
        page.extend_from_slice(&sequence.to_le_bytes());
        page.extend_from_slice(&[0; 4]);
        page.push(table.len() as u8);
        page.extend(table);
        for packet in packets {
            page.extend_from_slice(packet);
        }
        let crc = ogg_crc(&page).to_le_bytes();
        page[22..26].copy_from_slice(&crc);
        page
    }

    #[test]
    fn an_ogg_comment_packet_is_emptied_and_the_page_checksum_is_right() {
        let mut comment = b"\x03vorbis".to_vec();
        comment.extend_from_slice(&6u32.to_le_bytes());
        comment.extend_from_slice(b"Vendor");
        comment.extend_from_slice(&1u32.to_le_bytes());
        comment.extend_from_slice(&13u32.to_le_bytes());
        comment.extend_from_slice(b"ARTIST=Sender");
        comment.push(1);
        let mut file = ogg_page(0, &[b"\x01vorbis-id"]);
        file.extend(ogg_page(1, &[&comment, b"\x05vorbis-setup"]));
        file.extend(ogg_page(2, &[b"audio"]));
        let after = strip(&file).unwrap();
        assert_eq!(after.len(), file.len());
        let text = String::from_utf8_lossy(&after);
        assert!(!text.contains("Sender") && !text.contains("Vendor"));
        assert!(text.contains("vorbis-setup") && text.contains("audio"));
        let second = 27 + 1 + 10;
        let page = &after[second..];
        let stored = u32::from_le_bytes(page[22..26].try_into().unwrap());
        let size = 27
            + usize::from(page[26])
            + page[27..27 + usize::from(page[26])]
                .iter()
                .map(|&n| usize::from(n))
                .sum::<usize>();
        assert_eq!(
            stored,
            ogg_crc(&page[..size]),
            "the checksum was written again"
        );
        assert_eq!(page[27 + usize::from(page[26]) + 7 + 8], 1, "framing bit");
        assert!(strip(&after).is_none());
    }

    fn mkv() -> Vec<u8> {
        fn element(id: &[u8], body: &[u8]) -> Vec<u8> {
            let mut out = id.to_vec();
            out.push(0x80 | body.len() as u8);
            out.extend_from_slice(body);
            out
        }
        let title = element(&[0x7B, 0xA9], b"Secret");
        let mut inside = title;
        inside.extend(element(&[0x44, 0x61], &[1, 2, 3, 4, 5, 6, 7, 8]));
        let info = element(&[0x15, 0x49, 0xA9, 0x66], &inside);
        let tags = element(&[0x12, 0x54, 0xC3, 0x67], b"Sender wrote this");
        let cluster = element(&[0x1F, 0x43, 0xB6, 0x75], b"frames");
        let mut segment = info;
        segment.extend(tags);
        segment.extend(cluster);
        let mut out = element(&[0x1A, 0x45, 0xDF, 0xA3], b"webm");
        out.extend(element(&[0x18, 0x53, 0x80, 0x67], &segment));
        out
    }

    #[test]
    fn a_matroska_file_loses_its_tags_and_title_and_keeps_its_size_and_frames() {
        let file = mkv();
        let after = strip(&file).unwrap();
        assert_eq!(after.len(), file.len());
        let text = String::from_utf8_lossy(&after);
        assert!(!text.contains("Sender") && !text.contains("Secret"));
        assert!(
            !after.windows(8).any(|w| w == [1, 2, 3, 4, 5, 6, 7, 8]),
            "the date"
        );
        assert!(text.contains("frames") && text.contains("webm"));
        let tags_at = file
            .windows(4)
            .position(|w| w == [0x12, 0x54, 0xC3, 0x67])
            .unwrap();
        assert_eq!(after[tags_at], 0xEC, "a Void element now");
        // The element after it is still where it was.
        assert_eq!(&after[after.len() - 11..], &file[file.len() - 11..]);
        assert!(strip(&after).is_none());
    }

    fn plain_zip() -> Vec<u8> {
        let name = b"a.txt";
        let data = b"hello";
        let extra: Vec<u8> = [&[0x55u8, 0x54, 5, 0, 1, 9, 9, 9, 9][..]].concat();
        let mut local = b"PK\x03\x04\x0A\0\0\0\0\0".to_vec();
        local.extend_from_slice(&[0x12, 0x34, 0x56, 0x78]);
        local.extend_from_slice(&[0; 12]);
        local.extend_from_slice(&(name.len() as u16).to_le_bytes());
        local.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        local.extend_from_slice(name);
        local.extend_from_slice(&extra);
        local.extend_from_slice(data);
        let mut central = b"PK\x01\x02\x14\0\x0A\0\0\0\0\0".to_vec();
        central.extend_from_slice(&[0x12, 0x34, 0x56, 0x78]);
        central.extend_from_slice(&[0; 12]);
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        central.extend_from_slice(&4u16.to_le_bytes());
        central.extend_from_slice(&[0; 8]);
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(name);
        central.extend_from_slice(&extra);
        central.extend_from_slice(b"note");
        let mut out = local.clone();
        let dir_at = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(b"PK\x05\x06\0\0\0\0\x01\0\x01\0");
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&dir_at.to_le_bytes());
        out.extend_from_slice(&6u16.to_le_bytes());
        out.extend_from_slice(b"secret");
        out
    }

    #[test]
    fn a_plain_zip_loses_times_owner_fields_and_comments_and_keeps_its_layout() {
        let zip = plain_zip();
        let after = strip(&zip).unwrap();
        assert_eq!(after.len(), zip.len());
        let text = String::from_utf8_lossy(&after);
        assert!(!text.contains("secret") && !text.contains("note"));
        assert!(text.contains("a.txt") && text.contains("hello"));
        assert_eq!(&after[10..14], &[0, 0, 0x21, 0], "1 January 1980");
        assert!(after[after.len() - 6..].iter().all(|&b| b == 0));
        assert!(!after.windows(4).any(|w| w == [0x55, 0x54, 5, 0]));
        assert!(strip(&after).is_none());
    }

    #[test]
    fn a_stored_picture_inside_an_office_document_loses_its_own_hidden_details() {
        use std::io::Write;
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, data) in [
            ("[Content_Types].xml", &b"<T/>"[..]),
            ("docProps/core.xml", b"<a>who</a>"),
            ("word/media/image1.jpeg", &jpeg(true)),
        ] {
            zip.start_file(name, options).unwrap();
            zip.write_all(data).unwrap();
        }
        let doc = zip.finish().unwrap().into_inner();
        let after = strip(&doc).unwrap();
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(after)).unwrap();
        let mut picture = Vec::new();
        std::io::Read::read_to_end(
            &mut archive.by_name("word/media/image1.jpeg").unwrap(),
            &mut picture,
        )
        .unwrap();
        assert_eq!(picture, strip(&jpeg(true)).unwrap());
    }

    fn tar() -> Vec<u8> {
        let mut header = vec![0u8; 512];
        header[..5].copy_from_slice(b"a.txt");
        header[100..108].copy_from_slice(b"0000644\0");
        header[108..116].copy_from_slice(b"0001750\0");
        header[116..124].copy_from_slice(b"0001750\0");
        header[124..136].copy_from_slice(b"00000000005\0");
        header[136..148].copy_from_slice(b"14000000000\0");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        header[265..270].copy_from_slice(b"alice");
        header[297..302].copy_from_slice(b"staff");
        let sum = format!("{:06o}\0 ", tar_checksum(&header));
        header[148..156].copy_from_slice(sum.as_bytes());
        let mut out = header;
        let mut data = vec![0u8; 512];
        data[..5].copy_from_slice(b"hello");
        out.extend(data);
        out.extend(vec![0u8; 1024]);
        out
    }

    fn gzip() -> Vec<u8> {
        let mut out = vec![0x1F, 0x8B, 8, 8, 0x80, 0x51, 0x2F, 0x5A, 0, 3];
        out.extend_from_slice(b"secret.txt\0");
        out.extend_from_slice(b"compressed-bytes");
        out
    }

    fn aiff() -> Vec<u8> {
        let mut body = b"AIFF".to_vec();
        body.extend_from_slice(b"NAME\0\0\0\x06Secret");
        body.extend_from_slice(b"SSND\0\0\0\x04wxyz");
        let mut out = b"FORM".to_vec();
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend(body);
        out
    }

    #[test]
    fn tar_gzip_and_aiff_lose_names_owners_and_times_and_keep_the_content() {
        let tar = tar();
        let after = strip(&tar).unwrap();
        assert_eq!(after.len(), tar.len());
        let text = String::from_utf8_lossy(&after);
        assert!(!text.contains("alice") && !text.contains("staff"));
        assert!(!text.contains("1750") && !text.contains("14000000000"));
        assert!(text.contains("a.txt") && text.contains("hello"));
        assert!(looks_like_tar(&after), "the checksum is right again");
        assert!(strip(&after).is_none());
        let gz = gzip();
        let after = strip(&gz).unwrap();
        assert_eq!(&after[4..8], &[0; 4]);
        assert!(!String::from_utf8_lossy(&after).contains("secret.txt"));
        assert!(after.ends_with(b"compressed-bytes"));
        assert!(strip(&after).is_none());
        let aiff = aiff();
        let after = strip(&aiff).unwrap();
        assert!(!String::from_utf8_lossy(&after).contains("Secret"));
        assert!(after.ends_with(b"wxyz"));
        assert!(strip(&after).is_none());
    }

    #[test]
    fn an_mp4_loses_its_creation_times_and_an_mp3_its_ape_tag() {
        let boxed = |kind: &[u8; 4], body: &[u8]| {
            let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
            out
        };
        let mut mvhd = vec![0u8, 0, 0, 0, 0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xBA, 0xBE];
        mvhd.extend_from_slice(&[0, 0, 3, 232]);
        let mut mp4 = boxed(b"ftyp", b"isom\0\0\0\0isom");
        mp4.extend(boxed(b"moov", &boxed(b"mvhd", &mvhd)));
        let after = strip(&mp4).unwrap();
        assert_eq!(after.len(), mp4.len());
        assert!(!after.windows(4).any(|w| w == [0xDE, 0xAD, 0xBE, 0xEF]));
        assert!(after.ends_with(&[0, 0, 3, 232]), "the time scale stays");
        assert!(strip(&after).is_none());

        let mut mp3 = vec![0xFF, 0xFB, 0x90, 0x00];
        mp3.resize(100, 7);
        let mut ape = b"APETAGEX".to_vec();
        ape.extend_from_slice(&2000u32.to_le_bytes());
        ape.extend_from_slice(&(32u32 + 16).to_le_bytes());
        ape.extend_from_slice(&1u32.to_le_bytes());
        ape.extend_from_slice(&0u32.to_le_bytes());
        ape.extend_from_slice(&[0; 8]);
        let mut tag = b"ITEMSECRETVALUE!".to_vec();
        tag.extend(ape);
        mp3.extend(tag);
        let after = strip(&mp3).unwrap();
        assert_eq!(after.len(), 100, "the APE tag is cut off");
        assert!(!String::from_utf8_lossy(&after).contains("SECRET"));
        assert_eq!(&after[..100], &mp3[..100]);
        assert!(strip(&after).is_none());
    }

    #[test]
    fn a_deflated_picture_inside_an_office_document_is_stripped_and_packed_again() {
        use std::io::{Read, Write};
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, data) in [
            ("[Content_Types].xml", &b"<T/>"[..]),
            ("docProps/core.xml", b"<a>who</a>"),
        ] {
            zip.start_file(name, options).unwrap();
            zip.write_all(data).unwrap();
        }
        let mut doc = zip.finish().unwrap().into_inner();
        // Add a deflated entry by hand to a document written without
        // compression support: build the three pieces and splice them in.
        let picture = jpeg(true);
        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&picture).unwrap();
        let packed = encoder.finish().unwrap();
        let name = b"word/media/p.jpeg";
        let dir_at = le32(&doc, doc.len() - 22 + 16).unwrap();
        let central = doc[dir_at..doc.len() - 22].to_vec();
        let mut entry = b"PK\x03\x04\x14\0\0\0\x08\0\0\0\x21\0".to_vec();
        entry.extend_from_slice(&crc32(&picture).to_le_bytes());
        entry.extend_from_slice(&(packed.len() as u32).to_le_bytes());
        entry.extend_from_slice(&(picture.len() as u32).to_le_bytes());
        entry.extend_from_slice(&(name.len() as u16).to_le_bytes());
        entry.extend_from_slice(&0u16.to_le_bytes());
        entry.extend_from_slice(name);
        entry.extend_from_slice(&packed);
        let mut record = b"PK\x01\x02\x14\0\x14\0\0\0\x08\0\0\0\x21\0".to_vec();
        record.extend_from_slice(&crc32(&picture).to_le_bytes());
        record.extend_from_slice(&(packed.len() as u32).to_le_bytes());
        record.extend_from_slice(&(picture.len() as u32).to_le_bytes());
        record.extend_from_slice(&(name.len() as u16).to_le_bytes());
        record.extend_from_slice(&[0; 12]);
        record.extend_from_slice(&(dir_at as u32).to_le_bytes());
        record.extend_from_slice(name);
        let mut rebuilt = doc[..dir_at].to_vec();
        rebuilt.extend(entry);
        let new_dir = rebuilt.len() as u32;
        rebuilt.extend(central);
        rebuilt.extend(record);
        let total = 3u16;
        let dir_len = (rebuilt.len() as u32) - new_dir;
        rebuilt.extend_from_slice(b"PK\x05\x06\0\0\0\0");
        rebuilt.extend_from_slice(&total.to_le_bytes());
        rebuilt.extend_from_slice(&total.to_le_bytes());
        rebuilt.extend_from_slice(&dir_len.to_le_bytes());
        rebuilt.extend_from_slice(&new_dir.to_le_bytes());
        rebuilt.extend_from_slice(&0u16.to_le_bytes());
        doc = rebuilt;
        let after = strip(&doc).unwrap();
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(after)).unwrap();
        // This build of the zip crate cannot inflate, so read the raw bytes.
        let mut raw = Vec::new();
        archive
            .by_name_raw(b"word/media/p.jpeg")
            .unwrap()
            .read_to_end(&mut raw)
            .unwrap();
        let mut got = Vec::new();
        flate2::read::DeflateDecoder::new(&raw[..])
            .read_to_end(&mut got)
            .unwrap();
        assert_eq!(got, strip(&picture).unwrap());
    }

    #[test]
    fn an_ogg_comment_packet_over_two_pages_is_emptied_on_both() {
        fn page(sequence: u32, kind: u8, table: &[u8], body: &[u8]) -> Vec<u8> {
            let mut out = b"OggS\0".to_vec();
            out.push(kind);
            out.extend_from_slice(&[0; 8]);
            out.extend_from_slice(&7u32.to_le_bytes());
            out.extend_from_slice(&sequence.to_le_bytes());
            out.extend_from_slice(&[0; 4]);
            out.push(table.len() as u8);
            out.extend_from_slice(table);
            out.extend_from_slice(body);
            let crc = ogg_crc(&out).to_le_bytes();
            out[22..26].copy_from_slice(&crc);
            out
        }
        let mut packet = b"\x03vorbis".to_vec();
        packet.extend_from_slice(&6u32.to_le_bytes());
        packet.extend_from_slice(b"Vendor");
        packet.extend_from_slice(&1u32.to_le_bytes());
        packet.extend_from_slice(&280u32.to_le_bytes());
        packet.extend_from_slice(b"ARTIST=");
        packet.extend(std::iter::repeat_n(b'x', 273));
        packet.push(1);
        assert_eq!(packet.len(), 306);
        let mut file = page(0, 2, &[10], b"\x01vorbis-id");
        let first = page(1, 0, &[255], &packet[..255]);
        let second = page(2, 1, &[51], &packet[255..]);
        let first_at = file.len();
        file.extend(first);
        file.extend(second);
        let after = strip(&file).unwrap();
        assert_eq!(after.len(), file.len());
        assert!(!String::from_utf8_lossy(&after).contains("xxxx"));
        assert_eq!(after[first_at + 27 + 1 + 15], 1, "framing bit");
        for (at, len) in [
            (first_at, 27 + 1 + 255),
            (first_at + 27 + 1 + 255, 27 + 1 + 51),
        ] {
            let stored = u32::from_le_bytes(after[at + 22..at + 26].try_into().unwrap());
            assert_eq!(stored, ogg_crc(&after[at..at + len]));
        }
        assert!(strip(&after).is_none());
        // A file that ends inside the packet is left alone.
        assert!(strip(&file[..first_at + 27 + 1 + 255]).is_none());
    }

    fn heic() -> Vec<u8> {
        fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
            out
        }
        fn infe(id: u16, kind: &[u8; 4], extra: &[u8]) -> Vec<u8> {
            let mut body = vec![2, 0, 0, 0];
            body.extend_from_slice(&id.to_be_bytes());
            body.extend_from_slice(&[0, 0]);
            body.extend_from_slice(kind);
            body.extend_from_slice(extra);
            boxed(b"infe", &body)
        }
        let build = |base: u32| {
            let mut iinf = vec![0, 0, 0, 0, 0, 3];
            iinf.extend(infe(1, b"hvc1", b"\0"));
            iinf.extend(infe(2, b"Exif", b"\0"));
            iinf.extend(infe(3, b"mime", b"\0application/rdf+xml\0"));
            let mut iloc = vec![0, 0, 0, 0, 0x44, 0, 0, 3];
            for (id, offset, length) in [(1u16, 0u32, 6u32), (2, 6, 10), (3, 16, 9)] {
                iloc.extend_from_slice(&id.to_be_bytes());
                iloc.extend_from_slice(&[0, 0, 0, 1]);
                iloc.extend_from_slice(&(base + offset).to_be_bytes());
                iloc.extend_from_slice(&length.to_be_bytes());
            }
            let mut meta = vec![0, 0, 0, 0];
            meta.extend(boxed(b"iinf", &iinf));
            meta.extend(boxed(b"iloc", &iloc));
            boxed(b"meta", &meta)
        };
        let ftyp = boxed(b"ftyp", b"heic\0\0\0\0mif1");
        let base = (ftyp.len() + build(0).len() + 8) as u32;
        let mut file = ftyp;
        file.extend(build(base));
        file.extend(boxed(b"mdat", b"PIXELSEXIF-SECRETxmp-here"));
        file
    }

    #[test]
    fn a_heic_loses_its_exif_and_xmp_items_and_keeps_the_picture_item() {
        let file = heic();
        let after = strip(&file).unwrap();
        assert_eq!(after.len(), file.len());
        let text = String::from_utf8_lossy(&after);
        assert!(text.contains("PIXELS") && !text.contains("SECRET") && !text.contains("xmp-here"));
        assert!(text.contains("hvc1") && !text.contains("Exif"));
        assert!(strip(&after).is_none());
    }

    #[test]
    fn an_epub_loses_creator_publisher_and_dates_but_keeps_its_title() {
        use std::io::{Read, Write};
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opf = b"<package><metadata><dc:title>Book</dc:title><dc:creator opf:role=\"aut\">Jane Doe</dc:creator><dc:date>2020-01-01</dc:date><dc:publisher/></metadata></package>";
        for (name, data) in [
            ("mimetype", &b"application/epub+zip"[..]),
            ("OEBPS/content.opf", &opf[..]),
        ] {
            zip.start_file(name, options).unwrap();
            zip.write_all(data).unwrap();
        }
        let book = zip.finish().unwrap().into_inner();
        let after = strip(&book).unwrap();
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(after.clone())).unwrap();
        let mut text = String::new();
        archive
            .by_name("OEBPS/content.opf")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text.len(), opf.len());
        assert!(text.contains("Book") && !text.contains("Jane") && !text.contains("2020"));
        assert!(text.contains("</dc:creator>"));
        assert!(strip(&after).is_none());
    }

    #[test]
    fn an_opendocument_file_loses_its_printer_and_view_settings() {
        use std::io::{Read, Write};
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, data) in [
            ("mimetype", &b"application/vnd.oasis.opendocument.text"[..]),
            ("content.xml", b"<text>hello</text>"),
            (
                "settings.xml",
                b"<config PrinterName=\"HR-Floor2-Laserjet\"/>",
            ),
        ] {
            zip.start_file(name, options).unwrap();
            zip.write_all(data).unwrap();
        }
        let doc = zip.finish().unwrap().into_inner();
        let after = strip(&doc).unwrap();
        let text = String::from_utf8_lossy(&after);
        assert!(!text.contains("Laserjet") && text.contains("<text>hello</text>"));
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(after.clone())).unwrap();
        let mut settings = String::new();
        archive
            .by_name("settings.xml")
            .unwrap()
            .read_to_string(&mut settings)
            .unwrap();
        assert!(settings.contains("document-settings"));
        assert!(strip(&after).is_none());
    }

    #[test]
    fn a_tar_with_extended_records_loses_owner_and_time_values_there_too() {
        let mut records = Vec::new();
        for record in [
            "uid=20768062",
            "mtime=1797300000.123456789",
            "uname=alice",
            "SCHILY.xattr.com.apple.provenance=secretvalue",
            "path=keep/this",
        ] {
            let length = record.len() + 4;
            let text = format!("{length} {record}\n");
            assert_eq!(text.len(), length);
            records.extend_from_slice(text.as_bytes());
        }
        let mut header = vec![0u8; 512];
        header[..11].copy_from_slice(b"PaxHeader/a");
        header[100..108].copy_from_slice(b"0000644\0");
        header[124..136].copy_from_slice(format!("{:011o}\0", records.len()).as_bytes());
        header[156] = b'x';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let sum = format!("{:06o}\0 ", tar_checksum(&header));
        header[148..156].copy_from_slice(sum.as_bytes());
        let mut file = header;
        records.resize(512, 0);
        file.extend(records);
        file.extend(tar());
        let after = strip(&file).unwrap();
        assert_eq!(after.len(), file.len());
        let text = String::from_utf8_lossy(&after);
        assert!(
            !text.contains("20768062") && !text.contains("1797300000") && !text.contains("alice")
        );
        assert!(text.contains("uid=00000000") && text.contains("mtime=0000000000.000000000"));
        assert!(!text.contains("secretvalue"), "extended attributes go");
        assert!(text.contains("path=keep/this"), "other records stay");
        assert!(looks_like_tar(&after));
        assert!(strip(&after).is_none());
    }

    #[test]
    fn a_gzip_file_without_its_name_is_still_a_valid_stream_start() {
        let after = strip(&gzip()).unwrap();
        assert_eq!(after[3] & 8, 0, "the name flag is cleared");
        assert_eq!(after.len(), gzip().len() - "secret.txt\0".len());
        assert_eq!(&after[..3], &[0x1F, 0x8B, 8]);
        assert_eq!(
            &after[10..],
            b"compressed-bytes",
            "the data follows the header at once"
        );
    }

    #[test]
    fn a_tar_gz_is_cleaned_inside_the_compression_too() {
        use std::io::{Read, Write};
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&tar()).unwrap();
        let packed = encoder.finish().unwrap();
        let after = strip(&packed).unwrap();
        let mut inner = Vec::new();
        flate2::read::MultiGzDecoder::new(&after[..])
            .read_to_end(&mut inner)
            .unwrap();
        let text = String::from_utf8_lossy(&inner);
        assert!(!text.contains("alice") && text.contains("hello"));
        assert!(looks_like_tar(&inner));
        assert!(strip(&after).is_none());
    }

    #[test]
    fn problems_found_by_an_independent_review_stay_fixed() {
        // A photo turned upright keeps its turn, and nothing else of its EXIF.
        let mut tiff = b"MM\0*\0\0\0\x08\0\x02".to_vec();
        tiff.extend_from_slice(&[0x01, 0x0F, 0, 2, 0, 0, 0, 6, 0, 0, 0, 0x26]); // Make
        tiff.extend_from_slice(&[0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0]); // Orientation 6
        tiff.extend_from_slice(&[0, 0, 0, 0]);
        tiff.extend_from_slice(b"Canon\0");
        let mut photo = vec![0xFF, 0xD8, 0xFF, 0xE1];
        photo.extend_from_slice(&((tiff.len() + 8) as u16).to_be_bytes());
        photo.extend_from_slice(b"Exif\0\0");
        photo.extend_from_slice(&tiff);
        photo.extend_from_slice(&[0xFF, 0xDA, 0, 4, 1, 2, 0x12, 0x34, 0xFF, 0xD9]);
        let after = strip(&photo).unwrap();
        assert!(!String::from_utf8_lossy(&after).contains("Canon"));
        assert_eq!(exif_orientation(&after[12..]), Some(6));
        assert!(strip(&after).is_none(), "the kept block is stable");

        // A self-closing metadata element does not swallow the drawing.
        let svg = b"<svg xmlns=\"x\"><metadata id=\"a\"/><circle r=\"5\"/><g><metadata>who</metadata></g></svg>";
        let after = String::from_utf8(strip(svg).unwrap()).unwrap();
        assert!(after.contains("<circle r=\"5\"/>") && !after.contains("who"));

        // An encrypted zip is left alone (its password check uses the time).
        let mut zip = plain_zip();
        let central = zip.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        zip[central + 8] |= 1;
        assert!(strip(&zip).is_none());

        // TIFF: document name and Windows author are details too.
        let mut tiff = b"II*\0\x08\0\0\0\x01\0".to_vec();
        tiff.extend_from_slice(&[13, 1, 2, 0, 12, 0, 0, 0, 26, 0, 0, 0, 0, 0, 0, 0]);
        tiff.extend_from_slice(b"C:/Jane/x.doc\0");
        let after = strip(&tiff).unwrap();
        assert!(!String::from_utf8_lossy(&after).contains("Jane"));

        // RTF: Word's own `\binfsxn` is not raw data; revision authors go.
        let rtf =
            b"{\\rtf1{\\info{\\author Jane Doe}}{\\*\\revtbl{Jane Doe;}}\\sectd\\binfsxn1 Hello}";
        let after = String::from_utf8(strip(rtf).unwrap()).unwrap();
        assert!(!after.contains("Jane") && after.contains("Hello"));
        assert!(strip(b"{\\rtf1{\\info{\\author Jane}}\\bin3 {}}").is_none());

        // EPUB: sort name, modified date and the table-of-contents author.
        let opf = b"<dc:creator opf:file-as=\"Doe, Jane\">Jane Doe</dc:creator><meta property=\"dcterms:modified\">2020-01-02T03:04:05Z</meta><dc:title>Book</dc:title>";
        let after = String::from_utf8(blank_opf(opf).unwrap()).unwrap();
        assert!(!after.contains("Jane") && !after.contains("2020") && after.contains("Book"));
        let ncx =
            b"<docAuthor><text>Jane Doe</text></docAuthor><docTitle><text>Book</text></docTitle>";
        let after = String::from_utf8(blank_opf(ncx).unwrap()).unwrap();
        assert!(!after.contains("Jane") && after.contains("Book"));

        // An encrypted PDF keeps its (cipher) strings.
        assert!(strip(b"%PDF-1.4\n/Author (x) /Encrypt 5 0 R").is_none());

        // A box too small to hold its times is not read past its end.
        let mut mp4 = b"\0\0\0\x14ftypisom\0\0\0\0isom".to_vec();
        mp4.extend_from_slice(&[0, 0, 0, 0x18, b'm', b'o', b'o', b'v']);
        mp4.extend_from_slice(&[0, 0, 0, 9, b'm', b'v', b'h', b'd', 0]);
        mp4.extend_from_slice(&[0xFF; 16]);
        assert!(strip(&mp4).is_none());
    }

    #[test]
    fn an_ape_tag_with_a_header_is_cut_off_with_its_header() {
        let mut mp3 = vec![0xFF, 0xFB, 0x90, 0x00];
        mp3.resize(100, 7);
        let mut header = b"APETAGEX".to_vec();
        header.extend_from_slice(&2000u32.to_le_bytes());
        header.extend_from_slice(&(32u32 + 16).to_le_bytes());
        header.extend_from_slice(&1u32.to_le_bytes());
        header.extend_from_slice(&0xA000_0000u32.to_le_bytes());
        header.extend_from_slice(&[0; 8]);
        let mut footer = header.clone();
        footer[20..24].copy_from_slice(&0x8000_0000u32.to_le_bytes());
        mp3.extend(header);
        mp3.extend_from_slice(b"ITEMSECRETVALUE!");
        mp3.extend(footer);
        // The size counts the items and the footer, not the header.
        let after = strip(&mp3).unwrap();
        assert_eq!(after.len(), 100, "header, items and footer are gone");
    }

    /// No input, cut short or damaged, may make a parser panic or index out of
    /// range: a bad file is sent as it was.
    #[test]
    fn damaged_files_of_every_kind_never_panic() {
        use std::io::Write;
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, data) in [
            ("[Content_Types].xml", &b"<T/>"[..]),
            ("docProps/core.xml", b"<a>who</a>"),
            ("word/media/a.jpeg", &jpeg(true)),
        ] {
            zip.start_file(name, options).unwrap();
            zip.write_all(data).unwrap();
        }
        let office = zip.finish().unwrap().into_inner();
        let boxes = |kind: &[u8; 4], body: &[u8]| {
            let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
            out
        };
        let mut mp4 = boxes(b"ftyp", b"isom\0\0\0\0isom");
        let inner = boxes(b"udta", b"abc");
        mp4.extend(boxes(b"moov", &inner));
        let mut tiff = b"II*\0\x08\0\0\0\x01\0".to_vec();
        tiff.extend_from_slice(&[15, 1, 2, 0, 6, 0, 0, 0, 26, 0, 0, 0, 0, 0, 0, 0]);
        tiff.extend_from_slice(b"Canon\0");
        let samples: Vec<Vec<u8>> = vec![
            jpeg(true),
            png(true),
            webp(true),
            gif(true),
            office,
            mp4,
            tiff,
            b"%PDF-1.4\n/Author (a (b) c) /Producer <41> /Creator (x\n<x:xmpmeta></x:xmpmeta>"
                .to_vec(),
            b"<svg><metadata>x</metadata></svg>".to_vec(),
            b"ID3\x03\0\0\0\0\0\x05abcde\xFF\xFB\x90\0".to_vec(),
            wav(),
            flac(),
            rtf(),
            ogg(),
            mkv(),
            plain_zip(),
            tar(),
            gzip(),
            aiff(),
            heic(),
        ];
        for sample in &samples {
            let _ = strip(sample);
            for cut in 0..sample.len() {
                let _ = strip(&sample[..cut]);
            }
            for at in 0..sample.len() {
                for value in [0u8, 0xFF, 0x7F, 0x80] {
                    let mut damaged = sample.clone();
                    damaged[at] = value;
                    let _ = strip(&damaged);
                }
            }
        }
    }
}
