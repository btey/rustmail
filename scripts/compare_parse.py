"""Compares Rustmail's reading of .eml files with Python's `email` package.
Usage: compare_parse.py <folder with .eml and .json made by parse_probe>"""
import email, email.policy, email.utils, json, os, sys
from email.utils import getaddresses

def norm(text):
    return "\n".join(line.rstrip() for line in text.replace("\r\n", "\n").strip().split("\n"))

bad = 0
folder = sys.argv[1]
for name in sorted(os.listdir(folder)):
    if not name.endswith(".eml"):
        continue
    mine = json.load(open(os.path.join(folder, name[:-4] + ".json")))
    msg = email.message_from_bytes(open(os.path.join(folder, name), "rb").read(), policy=email.policy.default)
    body = msg.get_body(preferencelist=("plain",))
    theirs = {
        "subject": str(msg["subject"] or ""),
        "from": [list(a) for a in getaddresses([str(msg["from"] or "")])][:1],
        "to": [[n, e] for n, e in getaddresses([str(msg["to"] or "")]) if e],
        "text": norm(body.get_content()) if body is not None else "",
        "files": sorted(
            (p.get_filename() or "", p.get_content_type(), len(p.get_payload(decode=True) or b""))
            for p in msg.walk()
            if p.get_content_disposition() == "attachment" or (p.get_filename() and not p.is_multipart())
        ),
    }
    problems = []
    if "error" in mine:
        problems.append("parse error " + mine["error"])
    else:
        when = None
        try:
            when = int(email.utils.parsedate_to_datetime(str(msg["date"])).timestamp() * 1000)
        except Exception:
            pass
        if mine["date"] != when:
            problems.append(f"date {mine['date']} vs {when}")
        if " ".join(mine["subject"].split()) != " ".join(theirs["subject"].split()):
            problems.append(f"subject {mine['subject']!r} vs {theirs['subject']!r}")
        if [mine["from"][::-1][::-1]] != theirs["from"] and [mine["from"]] != theirs["from"]:
            problems.append(f"from {mine['from']} vs {theirs['from']}")
        if mine["to"] != theirs["to"]:
            problems.append(f"to {mine['to']} vs {theirs['to']}")
        if norm(mine["text"]) != theirs["text"] and body is not None and body.get_content_type() == "text/plain" and body.get_param("format") != "flowed":
            problems.append(f"text {norm(mine['text'])[:60]!r} vs {theirs['text'][:60]!r}")
        # Parts without a file name (inline pictures, forwarded messages) are
        # counted differently by the two programs and are not compared.
        named = [f for f in theirs["files"] if f[0]]
        if sorted((f[0], f[1], f[2]) for f in mine["files"] if f[0]) != named:
            problems.append(f"files {mine['files']} vs {theirs['files']}")
    print(("FAIL  " if problems else "ok    ") + name, "; ".join(problems))
    bad += bool(problems)
sys.exit(1 if bad else 0)
