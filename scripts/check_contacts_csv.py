"""CSV contacts: Rustmail's export read by Python's csv module, and files
written by Python's csv module (several styles) read by Rustmail.
Usage: check_contacts_csv.py <probe binary command...> is not used; run via the shell script."""
import csv, io, json, subprocess, sys, os
probe, work = sys.argv[1], sys.argv[2]
run = lambda *a: subprocess.run([probe, *a], check=True)
bad = []
run("export", f"{work}/out.csv")
rows = list(csv.reader(open(f"{work}/out.csv", newline="", encoding="utf-8")))
names = [r[0] for r in rows[1:]]
if names != ["Zoë Müller, Jr.", "日本語 名前", "'=HYPERLINK(\"http://x\")", "Plain"]:
    bad.append(f"export names {names}")
if rows[1][-2] != "line one\nline two, with comma" or rows[1][7] != "1 Main St\nSpringfield":
    bad.append("export multi-line cells")
if rows[1][3] != 'Acme, Inc. "Quality"':
    bad.append("export quotes")
if any(len(r) != len(rows[0]) for r in rows):
    bad.append("export ragged rows")
people = [("Zoë Müller", "zoe@example.org", "note, with comma"), ("日本語", "nihon@example.org", "two\nlines"),
          ('Quote "Q"', "q@example.org", "x")]
styles = {
    "minimal": dict(encoding="utf-8", newline="", kw={}),
    "all-quoted": dict(encoding="utf-8", newline="", kw={"quoting": csv.QUOTE_ALL}),
    "bom": dict(encoding="utf-8-sig", newline="", kw={}),
    "semicolon": dict(encoding="utf-8", newline="", kw={"delimiter": ";"}),
    "lf-only": dict(encoding="utf-8", newline="", kw={"lineterminator": "\n"}),
}
for name, style in styles.items():
    path = f"{work}/in_{name}.csv"
    with open(path, "w", encoding=style["encoding"], newline="") as f:
        w = csv.writer(f, **style["kw"])
        w.writerow(["Name", "Email", "Notes"])
        w.writerows(people)
    run("import", path, f"{work}/in_{name}.json")
    got = [tuple(x) for x in json.load(open(f"{work}/in_{name}.json"))]
    if got != people:
        bad.append(f"import {name}: {got}")
for b in bad:
    print("FAIL", b)
print("ok csv" if not bad else "")
sys.exit(1 if bad else 0)
