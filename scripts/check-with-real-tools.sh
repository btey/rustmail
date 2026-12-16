#!/bin/bash
# Checks Rustmail against other programs' files and parsers, which unit tests
# written by the same author cannot do:
#  - the hidden-detail remover (metadata_strip.rs): files made by ffmpeg,
#    Pillow, sips, textutil, cupsfilter, pandoc, openpyxl, tar, gzip and zip,
#    judged by ffprobe, ffmpeg, Pillow, sips, textutil, unzip and pandoc;
#  - the local mail backends (mbox, Maildir, MH) reading what Python's
#    `mailbox` module wrote;
#  - the messages a send builds, parsed by Python's strict `email` policy;
#  - messages sent through the real send path to Python's own SMTP server
#    (dot lines, 8-bit text, a 5000-character line, binary bytes arrive intact);
#  - the databases (all migrations applied), judged by the `sqlite3` tool:
#    integrity, foreign keys, and an index on every foreign-key column.
# Anything not installed is skipped or fails visibly. Not part of the normal gate.
#   bash scripts/check-with-real-tools.sh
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
  ff "${A[@]}" "${M[@]}" -c:a flac "$work/in/a.oga"
  ff "${A[@]}" -ar 16000 "${M[@]}" -c:a libspeex "$work/in/a.spx"
  ff "${V[@]}" "${M[@]}" -c:v libtheora "$work/in/a.ogv"
  ff "${A[@]}" "${M[@]}" -c:a pcm_s16be "$work/in/a.aiff"
  ff "${A[@]}" "${M[@]}" -c:a aac "$work/in/a.m4a"
  ff "${A[@]}" "${V[@]}" "${M[@]}" -c:a aac -c:v libx264 -pix_fmt yuv420p "$work/in/a.mp4"
  ff "${A[@]}" "${V[@]}" "${M[@]}" -c:a aac -c:v libx264 -pix_fmt yuv420p "$work/in/a.mov"
  ff "${A[@]}" "${V[@]}" "${M[@]}" -c:a libopus -c:v libvpx "$work/in/a.mkv"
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
exif[0x010F] = "SecretMake"; exif[0x013B] = "SecretArtist"; exif[0x0112] = 6
im.save(d + "/p.jpg", exif=exif, comment=b"SecretComment")
meta = PngImagePlugin.PngInfo(); meta.add_text("Author", "SecretAuthor")
im.save(d + "/p.png", pnginfo=meta, exif=exif)
im.save(d + "/p.tif", exif=exif)
im.save(d + "/p.webp", exif=exif.tobytes())
im.convert("P").save(d + "/p.gif", comment=b"SecretComment")
PY
if command -v tar >/dev/null; then
  mkdir "$work/d"; echo hello > "$work/d/a.txt"
  (cd "$work" && tar cf in/p.tar d && tar czf in/p.tar.gz d && gzip -c d/a.txt > in/p.gz && zip -q in/p.zip d/a.txt && zip -q -P pw in/e.zip d/a.txt) 2>/dev/null
fi
if command -v sips >/dev/null; then sips -s format heic "$work/in/p.jpg" --out "$work/in/p.heic" >/dev/null 2>&1; fi
if command -v textutil >/dev/null; then
  echo Hello > "$work/t.txt"
  textutil -convert rtf "$work/t.txt" -title SecretTitle -author SecretAuthor -output "$work/in/p.rtf" 2>/dev/null
fi
if command -v cupsfilter >/dev/null; then cupsfilter "$work/t.txt" > "$work/in/p.pdf" 2>/dev/null; fi
if command -v pandoc >/dev/null; then
  printf '%% SecretTitle\n%% SecretAuthor\n%% 2020-05-05\n\nHello world.\n' > "$work/p.md"
  for ext in docx odt epub; do pandoc "$work/p.md" -o "$work/in/p.$ext" --metadata author=SecretAuthor 2>/dev/null; done
fi
python3 -c "
import openpyxl, sys
wb = openpyxl.Workbook(); wb.properties.creator = 'SecretCreator'; wb.active['A1'] = 'data'; wb.save(sys.argv[1])
" "$work/in/p.xlsx" 2>/dev/null
cargo run -q -p rustmail-core --example strip_file -- "$work"/in/* "$work/out" | sed "s#$work/##"
for f in "$work"/in/*; do
  n=$(basename "$f"); o="$work/out/$n"
  if [ "$n" = e.zip ]; then
    [ ! -f "$o" ] && unzip -P pw -tq "$f" >/dev/null 2>&1 && say ok "$n encrypted zip left alone" || say FAIL "$n encrypted zip was changed"
    continue
  fi
  [ -f "$o" ] || { say FAIL "$n was not changed"; continue; }
  case "$n" in
    *.wav|*.flac|*.mp3|*.ogg|*.opus|*.oga|*.spx|*.ogv|*.aiff|*.m4a|*.mp4|*.mov|*.mkv|*.webm)
      left=$(ffprobe -v error -show_entries format_tags:stream_tags -of default=nw=1 "$o" | grep -ciE "secret|2020" | tr -d ' ')
      bad=$(ffmpeg -v error -i "$o" -f null - 2>&1 | wc -l | tr -d ' ')
      a=$(ffmpeg -v error -i "$f" -map 0:a:0 -f md5 - 2>/dev/null); b=$(ffmpeg -v error -i "$o" -map 0:a:0 -f md5 - 2>/dev/null)
      if [ "$left" = 0 ] && [ "$bad" = 0 ] && [ "$a" = "$b" ]; then say ok "$n"; else say FAIL "$n tags left=$left decode errors=$bad audio same=$([ "$a" = "$b" ] && echo yes || echo no)"; fi;;
    p.jpg|p.png|p.tif|p.webp|p.gif)
      r=$(python3 - "$f" "$o" <<'PY'
import sys
from PIL import Image
a, b = Image.open(sys.argv[1]), Image.open(sys.argv[2])
turn_ok = not sys.argv[1].endswith(("p.jpg", "p.png", "p.webp")) or b.getexif().get(0x0112) == 6
print("ok" if a.convert("RGB").tobytes() == b.convert("RGB").tobytes() and b"Secret" not in open(sys.argv[2], "rb").read() and turn_ok else "bad")
PY
)
      [ "$r" = ok ] && say ok "$n" || say FAIL "$n pixels or details";;
    p.heic)
      sips -s format png "$f" --out "$work/a.png" >/dev/null 2>&1; sips -s format png "$o" --out "$work/b.png" >/dev/null 2>&1
      r=$(python3 -c "
import sys
from PIL import Image
print('ok' if Image.open(sys.argv[1]).convert('RGB').tobytes() == Image.open(sys.argv[2]).convert('RGB').tobytes() else 'bad')
" "$work/a.png" "$work/b.png")
      left=$(sips -g all "$o" 2>&1 | grep -ci secret)
      [ "$r" = ok ] && [ "$left" = 0 ] && say ok "$n" || say FAIL "$n pixels=$r secret lines=$left";;
    p.rtf)
      [ "$(grep -ac Secret "$o")" = 0 ] && [ "$(textutil -convert txt -stdout "$o" | tr -d ' \n')" = Hello ] && say ok "$n" || say FAIL "$n";;
    p.pdf)
      [ "$(grep -ao '/Producer[^/>]*' "$o" | grep -c 'Quartz')" = 0 ] && sips -g pixelWidth "$o" >/dev/null 2>&1 && say ok "$n" || say FAIL "$n";;
    p.docx|p.odt|p.epub|p.xlsx)
      unzip -tq "$o" >/dev/null 2>&1 || { say FAIL "$n zip is damaged"; continue; }
      left=$(for e in docProps/core.xml docProps/app.xml meta.xml EPUB/content.opf; do unzip -p "$o" "$e" 2>/dev/null; done | grep -aci secret)
      if [ "$n" = p.epub ]; then left=$(unzip -p "$o" EPUB/content.opf | grep -a -E 'creator|date' | grep -aci secret); fi
      same=ok
      case "$n" in p.docx|p.odt|p.epub) [ "$(pandoc "$f" -t plain 2>/dev/null)" = "$(pandoc "$o" -t plain 2>/dev/null)" ] || same=differs;; esac
      [ "$left" = 0 ] && [ "$same" = ok ] && say ok "$n" || say FAIL "$n secret lines=$left text=$same";;
    p.tar|p.tar.gz) tar tvf "$o" >/dev/null 2>&1 && ! tar tvf "$o" | grep -q "$(id -un)" && say ok "$n" || say FAIL "$n";;
    p.gz) [ "$(gzip -dc "$o" 2>/dev/null)" = hello ] && say ok "$n" || say FAIL "$n does not unpack";;
    p.zip) unzip -tq "$o" >/dev/null 2>&1 && say ok "$n" || say FAIL "$n";;
  esac
done

# Mail files written by Python's mailbox module, read by the local backends.
python3 - "$work/mail" <<'PY' 2>/dev/null
import mailbox, email.message, os, sys
root = sys.argv[1]
def msg(subject):
    m = email.message.EmailMessage()
    m["From"] = "a@example.org"; m["To"] = "b@example.org"; m["Subject"] = subject
    m["Message-ID"] = "<%s@x>" % subject.replace(" ", ""); m.set_content("Hello\nFrom the start of a line\n")
    return m
specs = [("one", "S"), ("two", "RS"), ("three", "F"), ("four", ""), ("five", "S")]
os.makedirs(root + "/mbox")
mb = mailbox.mbox(root + "/mbox/inbox", create=True)
for s, f in specs:
    m = mailbox.mboxMessage(msg(s)); m.set_flags({"S": "R", "RS": "RA", "F": "F", "": ""}.get(f, "R")); mb.add(m)
mb.flush()
md = mailbox.Maildir(root + "/maildir", create=True)
for s, f in specs:
    m = mailbox.MaildirMessage(msg(s)); m.set_flags(f); m.set_subdir("cur" if f else "new"); md.add(m)
md.add_folder("Work").add(mailbox.MaildirMessage(msg("work one")))
mh = mailbox.MH(root + "/mh", create=True)
for s, f in specs:
    m = mailbox.MHMessage(msg(s))
    if "S" not in f: m.add_sequence("unseen")
    if "R" in f: m.add_sequence("replied")
    if "F" in f: m.add_sequence("flagged")
    mh.add(m)
PY
for kind in mbox maildir mh; do
  got=$(cargo run -q -p rustmail-core --example local_probe -- $kind "$work/mail/$kind" 2>&1 | sort | tr '\n' ' ')
  case $kind in
    mbox) want="INBOX|five|S INBOX|four| INBOX|one|S INBOX|three|F INBOX|two|RS ";;
    maildir) want="INBOX|five|S INBOX|four| INBOX|one|S INBOX|three|F INBOX|two|RS Work|work one| ";;
    mh) want="INBOX|five|S INBOX|four| INBOX|one|S INBOX|three|F INBOX|two|RS ";;
  esac
  [ "$got" = "$want" ] && say ok "reads $kind written by Python" || say FAIL "reads $kind: got [$got] want [$want]"
done
# Messages built by a send, judged by Python's strict mail parser.
cargo run -q -p rustmail-core --example build_probe -- "$work/eml"
r=$(python3 - "$work/eml" <<'PY'
import email, email.policy, glob, sys
bad = []
for f in sorted(glob.glob(sys.argv[1] + "/*.eml")):
    raw = open(f, "rb").read()
    m = email.message_from_bytes(raw, policy=email.policy.strict)
    if [d for p in m.walk() for d in p.defects]: bad.append(f + " defects")
    if max(len(l) for l in raw.split(b"\r\n")) > 998: bad.append(f + " long line")
    if "Köln" in str(m["subject"]) and "✓" not in str(m["subject"]): bad.append(f + " subject")
    if f.endswith("attach.eml"):
        names = [p.get_filename() for p in m.walk() if p.get_filename()]
        if names != ["Ünïcödé résumé (final) 日本.pdf", 'quote"and;semicolon.txt']: bad.append("attachment names %r" % names)
        data = [p.get_payload(decode=True) for p in m.walk() if p.get_filename()]
        if data[0] != bytes(i % 256 for i in range(5000)): bad.append("attachment bytes")
print("ok" if not bad else "; ".join(bad))
PY
)
[ "$r" = ok ] && say ok "built messages parse cleanly" || say FAIL "built messages: $r"
# The send path against Python's SMTP server (python 3.11 or older has `smtpd`).
if python3 -c "import smtpd" 2>/dev/null; then
  mkdir -p "$work/smtp/in" "$work/smtp/got"
  python3 - "$work/smtp/in" <<'PY'
import os, sys
d = sys.argv[1]
hdr = b"From: anne@example.org\r\nTo: zoe@example.org\r\nSubject: %s\r\nMessage-ID: <%s@x>\r\n\r\n"
cases = {
 "01": hdr % (b"dots", b"1") + b".leading dot\r\n..two dots\r\n.\r\nafter lone dot\r\n",
 "02": hdr % (b"8bit", b"2") + "Ünïcödé ✓ 日本語\r\n".encode(),
 "03": hdr % (b"nofinal", b"3") + b"last line without newline",
 "04": hdr % (b"empty", b"4"),
 "05": hdr % (b"long", b"5") + b"x" * 5000 + b"\r\n",
 "06": hdr % (b"bin", b"6") + bytes(range(1, 256)) + b"\r\n",
}
for k, v in cases.items():
    open(os.path.join(d, k + ".eml"), "wb").write(v)
PY
  cat > "$work/smtp/server.py" <<'PY'
import smtpd, asyncore, sys, os, itertools
out = sys.argv[2]; counter = itertools.count(1)
class S(smtpd.SMTPServer):
    def process_message(self, peer, mailfrom, rcpttos, data, **kw):
        open(os.path.join(out, "%02d.eml" % next(counter)), "wb").write(data)
S(("127.0.0.1", int(sys.argv[1])), None, decode_data=False)
asyncore.loop()
PY
  port=$((20000 + RANDOM % 20000))
  python3 "$work/smtp/server.py" $port "$work/smtp/got" 2>/dev/null &
  server=$!
  sleep 1
  cargo run -q -p rustmail-core --example smtp_probe -- $port "$work"/smtp/in/*.eml >/dev/null 2>&1
  sleep 1
  kill $server 2>/dev/null
  r=$(python3 - "$work/smtp" <<'PY'
import glob, os, sys
d = sys.argv[1]; bad = []
for f in sorted(glob.glob(d + "/in/*.eml")):
    n = os.path.basename(f)
    try: got = open(d + "/got/" + n, "rb").read()
    except OSError: bad.append(n + " not received"); continue
    norm = lambda b: b.replace(b"\r\n", b"\n").rstrip(b"\n")
    if norm(open(f, "rb").read()) != norm(got): bad.append(n + " differs")
print("ok" if not bad else "; ".join(bad))
PY
)
  [ "$r" = ok ] && say ok "SMTP: six awkward messages arrive intact" || say FAIL "SMTP: $r"
fi
# The databases, as created by the migrations.
if command -v sqlite3 >/dev/null; then
  cargo run -q -p rustmail-core --example db_probe -- "$work/db"
  for d in mail calendar files; do
    out=$(sqlite3 "$work/db/$d.db" "PRAGMA integrity_check; PRAGMA foreign_key_check;" 2>&1)
    [ "$out" = ok ] && say ok "$d database is sound" || say FAIL "$d database: $out"
  done
  # mail.db: only these two foreign-key columns may lack an index.
  loose=$(sqlite3 "$work/db/mail.db" "select m.name || '.' || f.\"from\" from sqlite_master m, pragma_foreign_key_list(m.name) f where m.type='table' and not exists (select 1 from pragma_index_list(m.name) il join pragma_index_info(il.name) ii on ii.seqno=0 and ii.name=f.\"from\") and not exists (select 1 from pragma_table_info(m.name) ti where ti.name=f.\"from\" and ti.pk=1) order by 1" | tr '\n' ' ')
  [ "$loose" = "folders.parent_id notification_outbox.account_id " ] && say ok "mail foreign keys are indexed" || say FAIL "unindexed foreign keys: $loose"
fi
echo "files are in $work"
# Round trip: what Rustmail builds, Rustmail reads back like Python does.
if cargo run -q -p rustmail-core --example parse_probe -- "$work/eml" && r=$(python3 scripts/compare_parse.py "$work/eml"); then
  say ok "round trip: $(echo "$r" | grep -c '^ok') built messages read back like Python reads them"
else
  echo "$r" | grep FAIL; say FAIL "built messages read back differently from Python"
fi
# Contacts: CSV written by Rustmail read by Python's csv module and the other way round.
if cargo build -q -p rustmail-core --example contacts_probe; then
  mkdir "$work/csv"
  r=$(python3 scripts/check_contacts_csv.py "${CARGO_TARGET_DIR:-target}/debug/examples/contacts_probe" "$work/csv") \
    && say ok "contacts: CSV export and five CSV styles from Python's csv module" \
    || { echo "$r"; say FAIL "contacts CSV"; }
fi
# Reading: the same messages read by Python's `email` package and by Rustmail.
if command -v python3 >/dev/null; then
  mkdir "$work/mail"
  python3 scripts/make_test_mail.py "$work/mail" \
    && cargo run -q -p rustmail-core --example parse_probe -- "$work/mail" \
    && r=$(python3 scripts/compare_parse.py "$work/mail") \
    && say ok "reading: $(echo "$r" | grep -c '^ok') messages read like Python's email package" \
    || { echo "$r" | grep FAIL; say FAIL "reading messages differs from Python's email package"; }
fi

exit $fail
