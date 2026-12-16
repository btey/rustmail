# Removing hidden details from files you send

Settings > Preferences > Qubes OS features > "Remove hidden details from files
I send" (off by default; needs the Qubes master switch). The code is
`crates/rustmail-core/src/metadata_strip.rs`. Every change keeps the size of
the file or rewrites only the container; pictures, sound and text are never
decoded and encoded again (the one exception: pictures inside Office files are
inflated to be cleaned and deflated again). A file that does not parse cleanly,
is encrypted, or has nothing to remove is sent as it was.

| Kind | What goes |
| --- | --- |
| Pictures pasted into the message body | the same rules as attachments (they are sent as inline parts) |
| JPEG | EXIF, XMP, IPTC, comments, maker notes, multi-picture data, data after the end marker |
| PNG | text, time and EXIF chunks (the turn of the picture stays) |
| WebP, GIF | EXIF (the turn of a WebP stays), XMP, comments |
| HEIC, AVIF | the Exif and XMP items (zeroed and renamed) |
| TIFF and camera raw with a TIFF header | make, model, program, dates, author, copyright, XMP, IPTC, every EXIF and GPS value |
| PDF | author, creator, producer, subject, keywords, dates (also when kept in their own object), XMP (title stays; object streams not read) |
| Office and OpenDocument | property files; comment and tracked-change authors; the preview picture (it becomes empty); pictures in the media folder (stored or deflated) |
| EPUB | creator, contributor, publisher, date and rights in the package file |
| Any zip | entry times (set to 1980), timestamp and owner fields, comments |
| tar, gzip | owners, names, times; gzip file name and time (every member of a multi-member gzip) |
| SVG | metadata element, editor file names |
| MP4, MOV, M4A | user data, metadata and XMP boxes, creation times |
| MP3 | ID3v1, ID3v2, APEv2 |
| WAV, AVI, AIFF, FLAC, Ogg Vorbis, Opus, Speex, Theora and Ogg FLAC | info, comment, picture and broadcast blocks |
| Matroska, WebM | tags, title, date |
| RTF | author, title and dates |

Not covered: compressed PDF object streams, encrypted files, text inside
documents, pictures nested inside other archives, legacy `.doc`/`.xls`,
other video and audio formats, tar extended records. Zeroed GPS values still
read as 0 in some tools. `scripts/check-with-real-tools.sh` checks audio, video, pictures and archives
with ffmpeg, Pillow, tar, gzip and unzip (round 104). Office programs, readers
for EPUB and HEIC, and PDF viewers were not used; see
`docs/qubes-test-plan.md` section 6.
