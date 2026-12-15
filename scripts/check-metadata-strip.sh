#!/bin/bash
# Checks the hidden-detail remover (crates/rustmail-core/src/metadata_strip.rs)
# against files made by real tools and judged by real tools: ffmpeg/ffprobe
# for audio and video, Pillow for pictures, tar, gzip and unzip for archives.
# Anything not installed is skipped. Not part of the normal gate.
#   bash scripts/check-metadata-strip.sh
set -u
export PATH="$HOME/.local/share/mise/shims:$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/.." || exit 2
work=$(mktemp -d "${TMPDIR:-/tmp}/strip-check.XXXXXX") || exit 2
mkdir "$work/in" "$work/out"
fail=0
say() { printf '%-6s %s\n' "$1" "$2"; if [ "$1" = FAIL ]; then fail=1; fi; return 0; }
M=(-metadata title=SecretTitle -metadata artist=SecretArtist -metadata comment=SecretComment -metadata creation_time=2020-05-05T05:05:05Z)
A=(-f lavfi -i sine=frequency=440:duration=1)
V=(-f lavfi -i color=c=red:s=64x64:d=1:r=10)
if command -v ffmpeg >/dev/null; then
  ff() { ffmpeg -v error -y "$@"; }
  ff "${A[@]}" "${M[@]}" "$work/in/a.wav"
  ff "${A[@]}" "${M[@]}" -c:a flac "$work/in/a.flac"
  ff "${A[@]}" "${M[@]}" -c:a libmp3lame -id3v2_version 3 -write_id3v1 1 "$work/in/a.mp3"
  ff "${A[@]}" "${M[@]}" -c:a libvorbis "$work/in/a.ogg"
  ff "${A[@]}" "${M[@]}" -c:a libopus "$work/in/a.opus"
  ff "${A[@]}" "${M[@]}" -c:a pcm_s16be "$work/in/a.aiff"
  ff "${A[@]}" "${M[@]}" -c:a aac "$work/in/a.m4a"
  ff "${A[@]}" "${V[@]}" "${M[@]}" -c:a aac -c:v libx264 -pix_fmt yuv420p "$work/in/a.mp4"
  ff "${A[@]}" "${V[@]}" "${M[@]}" -c:a libopus -c:v libvpx "$work/in/a.webm"
fi
python3 - "$work/in" <<'PY' 2>/dev/null
import sys
from PIL import Image, PngImagePlugin
d = sys.argv[1]
im = Image.new("RGB", (64, 48))
for x in range(64):
    for y in range(48):
        im.putpixel((x, y), ((x * 4) % 256, (y * 5) % 256, (x * y) % 256))
exif = Image.Exif()
exif[0x010F] = "SecretMake"; exif[0x013B] = "SecretArtist"
im.save(d + "/p.jpg", exif=exif, comment=b"SecretComment")
meta = PngImagePlugin.PngInfo(); meta.add_text("Author", "SecretAuthor")
im.save(d + "/p.png", pnginfo=meta)
im.save(d + "/p.tif", exif=exif)
im.save(d + "/p.webp", exif=exif.tobytes())
PY
if command -v tar >/dev/null; then
  mkdir "$work/d"; echo hello > "$work/d/a.txt"
  (cd "$work" && tar cf in/p.tar d && tar czf in/p.tar.gz d && gzip -c d/a.txt > in/p.gz && zip -q in/p.zip d/a.txt) 2>/dev/null
fi
cargo run -q -p rustmail-core --example strip_file -- "$work"/in/* "$work/out" | sed "s#$work/##"
for f in "$work"/in/*; do
  n=$(basename "$f"); o="$work/out/$n"
  [ -f "$o" ] || { say FAIL "$n was not changed"; continue; }
  case "$n" in
    *.wav|*.flac|*.mp3|*.ogg|*.opus|*.aiff|*.m4a|*.mp4|*.webm)
      left=$(ffprobe -v error -show_entries format_tags:stream_tags -of default=nw=1 "$o" | grep -ciE "secret|2020" | tr -d ' ')
      bad=$(ffmpeg -v error -i "$o" -f null - 2>&1 | wc -l | tr -d ' ')
      a=$(ffmpeg -v error -i "$f" -map 0:a:0 -f md5 - 2>/dev/null); b=$(ffmpeg -v error -i "$o" -map 0:a:0 -f md5 - 2>/dev/null)
      if [ "$left" = 0 ] && [ "$bad" = 0 ] && [ "$a" = "$b" ]; then say ok "$n"; else say FAIL "$n tags left=$left decode errors=$bad audio same=$([ "$a" = "$b" ] && echo yes || echo no)"; fi;;
    p.jpg|p.png|p.tif|p.webp)
      r=$(python3 - "$f" "$o" <<'PY'
import sys
from PIL import Image
a, b = Image.open(sys.argv[1]), Image.open(sys.argv[2])
print("ok" if a.convert("RGB").tobytes() == b.convert("RGB").tobytes() and b"Secret" not in open(sys.argv[2], "rb").read() else "bad")
PY
)
      [ "$r" = ok ] && say ok "$n" || say FAIL "$n pixels or details";;
    p.tar|p.tar.gz) tar tvf "$o" >/dev/null 2>&1 && ! tar tvf "$o" | grep -q "$(id -un)" && say ok "$n" || say FAIL "$n";;
    p.gz) [ "$(gzip -dc "$o" 2>/dev/null)" = hello ] && say ok "$n" || say FAIL "$n does not unpack";;
    p.zip) unzip -tq "$o" >/dev/null 2>&1 && say ok "$n" || say FAIL "$n";;
  esac
done
echo "files are in $work"
exit $fail
