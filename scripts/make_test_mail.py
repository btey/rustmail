import sys, email.message, email.policy
from email.message import EmailMessage
from email.utils import formataddr
d=sys.argv[1]
def save(n,m): open(f"{d}/{n}.eml","wb").write(m.as_bytes())
cases=[]
def base(subject,body,cs=None,cte=None,sender=("Zoë Müller","zoe@example.org")):
    m=EmailMessage(policy=email.policy.SMTP)
    m["Subject"]=subject; m["From"]=formataddr(sender); m["To"]="Bob <bob@example.org>, \"Doe, Jane\" <jane@example.org>"
    m["Date"]="Tue, 15 Dec 2026 10:00:00 +0000"; m["Message-ID"]="<x@example.org>"
    if cs: m.set_content(body,charset=cs,cte=cte or "quoted-printable") if False else m.set_content(body,cte=cte or "8bit",charset=cs)
    else: m.set_content(body)
    return m
save("utf8",base("Grüße aus Köln ✓","Ünïcödé body ✓\nsecond line\n",cs="utf-8",cte="8bit"))
save("qp",base("Café","Café au lait — déjà vu\n",cs="utf-8",cte="quoted-printable"))
save("b64",base("日本語の件名","これは本文です。\n",cs="utf-8",cte="base64"))
m=base("Cyrillic","Привет, мир\n",cs="koi8-r",cte="8bit"); save("koi8",m)
m=base("Win1251","Привет, мир\n",cs="windows-1251",cte="quoted-printable"); save("cp1251",m)
m=base("Latin1","Café à la carte\n",cs="iso-8859-1",cte="quoted-printable"); save("latin1",m)
m=base("Long subject "+"word "*40,"x\n"); save("longsubject",m)
m=base("With files","Body here\n")
m.add_attachment(b"%PDF-1.4 fake",maintype="application",subtype="pdf",filename="Rechnung März ü.pdf")
m.add_attachment(b"a,b\n1,2\n",maintype="text",subtype="csv",filename="data "+"long"*30+".csv")
m.add_attachment(b"\x89PNG\r\n\x1a\nxxxx",maintype="image",subtype="png",filename="日本語.png")
save("attachments",m)
m=base("Alternative","plain part\n"); m.add_alternative("<p>html <b>part</b></p>",subtype="html"); save("alternative",m)
m=base("Related","plain\n"); m.add_alternative("<p>x<img src=\"cid:img1\"></p>",subtype="html")
m.get_payload()[1].add_related(b"\x89PNG\r\n\x1a\nyy",maintype="image",subtype="png",cid="<img1>"); save("related",m)
m=base("Nested","outer\n")
inner=base("Inner subject","inner body\n"); m.add_attachment(inner)
save("nested_rfc822",m)
m=base("Empty body",""); save("empty",m)
m=base("Trailing spaces and long lines","line with trailing   \n"+"x"*2000+"\n"); save("longline",m)
raw=b'Subject: =?UTF-8?B?4pyT?= =?UTF-8?Q?_=C3=BCber?=\r\nFrom: =?ISO-8859-1?Q?Andr=E9?= <a@example.org>\r\nTo: undisclosed-recipients:;\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=us-ascii\r\n\r\nplain\r\n'
open(f"{d}/rawwords.eml","wb").write(raw)
raw=b'From: a@example.org\r\nTo: b@example.org\r\nSubject: bare LF\nMIME-Version: 1.0\nContent-Type: multipart/mixed; boundary="B"\n\n--B\nContent-Type: text/plain\n\nhello\n--B\nContent-Type: application/octet-stream; name*0*=UTF-8\'\'long%20; name*1*=%C3%BCber.bin\nContent-Disposition: attachment\nContent-Transfer-Encoding: base64\n\nAAEC\n--B--\n'
open(f"{d}/rfc2231.eml","wb").write(raw)
# Older character sets and awkward headers.
for n, cs, text in [("jis", "iso-2022-jp", "日本語のテキスト\n"), ("sjis", "shift_jis", "日本語のテキスト\n"),
                    ("euckr", "euc-kr", "한국어 텍스트\n"), ("gbk", "gb2312", "中文文本\n"),
                    ("big5", "big5", "中文文字\n"), ("cp1252", "windows-1252", "“smart” quotes — €5\n"),
                    ("utf16", "utf-16", "wide text ✓\n")]:
    body = text.encode(cs)
    hdr = f"From: a@example.org\r\nTo: b@example.org\r\nSubject: {n}\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset={cs}\r\nContent-Transfer-Encoding: base64\r\n\r\n"
    import base64
    open(f"{d}/cs_{n}.eml", "wb").write(hdr.encode() + base64.encodebytes(body).replace(b"\n", b"\r\n"))
raw = (b'From: "Doe, Jane \\"JD\\"" <jane@example.org>\r\nTo: Group: a@example.org, B <b@example.org>;, c@example.org\r\n'
       b'Subject: folded\r\n   subject   line\r\n\twith tab\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary="q"\r\n\r\n'
       b'--q\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nhi\r\n--q\r\nContent-Type: text/plain; name="a;b\\"c.txt"\r\n'
       b'Content-Disposition: attachment; filename="a;b\\"c.txt"\r\n\r\ndata\r\n--q--\r\n')
open(f"{d}/awkward_headers.eml", "wb").write(raw)
# Not here: base64 without its closing '=' padding loses its last bytes in the
# mail-parser crate (Python's email keeps them); noted in ROADMAP.md.
raw = (b'From: a@example.org\r\nTo: b@example.org\r\nSubject: =?UTF-8?Q?split_=E2?= =?UTF-8?Q?=9C=93_mid_char?=\r\nMIME-Version: 1.0\r\nContent-Type: text/plain\r\n\r\nbody\r\n')
open(f"{d}/split_word.eml", "wb").write(raw)

# Dates as they come in the wild.
for n, value in [("d_zone_name", "Tue, 15 Dec 2026 10:00:00 GMT"), ("d_offset", "Tue, 15 Dec 2026 10:00:00 -0500"),
                 ("d_noday", "15 Dec 2026 10:00:00 +0100"), ("d_comment", "Tue, 15 Dec 2026 10:00:00 +0000 (UTC)"),
                 ("d_twodigit", "Tue, 15 Dec 26 10:00:00 +0000"), ("d_noseconds", "Tue, 15 Dec 2026 10:00 +0000"),
                 ("d_est", "Tue, 15 Dec 2026 10:00:00 EST"), ("d_wrongday", "Mon, 15 Dec 2026 10:00:00 +0000"),
                 ("d_half", "Tue, 15 Dec 2026 10:00:00 +0530"), ("d_lower", "tue, 15 dec 2026 10:00:00 +0000")]:
    open(f"{d}/{n}.eml", "wb").write(f"From: a@example.org\r\nTo: b@example.org\r\nSubject: {n}\r\nDate: {value}\r\n\r\nx\r\n".encode())

# Structures: signed, report, calendar invite, text with an attached text file.
sig = (b'From: a@example.org\r\nTo: b@example.org\r\nSubject: signed\r\nMIME-Version: 1.0\r\n'
       b'Content-Type: multipart/signed; protocol="application/pgp-signature"; micalg=pgp-sha256; boundary="S"\r\n\r\n'
       b'--S\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nsigned text\r\n--S\r\n'
       b'Content-Type: application/pgp-signature; name="signature.asc"\r\nContent-Disposition: attachment; filename="signature.asc"\r\n\r\n'
       b'-----BEGIN PGP SIGNATURE-----\r\nabc\r\n-----END PGP SIGNATURE-----\r\n--S--\r\n')
open(f"{d}/signed.eml", "wb").write(sig)
dsn = (b'From: MAILER-DAEMON@example.org\r\nTo: b@example.org\r\nSubject: Undelivered\r\nMIME-Version: 1.0\r\n'
       b'Content-Type: multipart/report; report-type=delivery-status; boundary="R"\r\n\r\n'
       b'--R\r\nContent-Type: text/plain\r\n\r\nYour message could not be delivered.\r\n--R\r\n'
       b'Content-Type: message/delivery-status\r\n\r\nReporting-MTA: dns; example.org\r\n\r\nFinal-Recipient: rfc822; x@example.org\r\n--R--\r\n')
open(f"{d}/dsn.eml", "wb").write(dsn)
cal = (b'From: a@example.org\r\nTo: b@example.org\r\nSubject: invite\r\nMIME-Version: 1.0\r\n'
       b'Content-Type: multipart/alternative; boundary="C"\r\n\r\n--C\r\nContent-Type: text/plain\r\n\r\nPlease come.\r\n--C\r\n'
       b'Content-Type: text/calendar; method=REQUEST; charset=utf-8\r\n\r\nBEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n--C--\r\n')
open(f"{d}/invite.eml", "wb").write(cal)
m = base("Text attachment named like body", "Body\n")
m.add_attachment("just text\n", filename="notes.txt")
save("textattach", m)
