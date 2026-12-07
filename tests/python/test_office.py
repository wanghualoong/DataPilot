"""office tool helpers: PDF page images + text, formula error check (LibreOffice itself is exercised by the Rust tests)."""
import os, sys, tempfile

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
sys.path.insert(0, os.path.join(ROOT, "Resources", "kernel"))
from dataagent import office  # noqa: E402


def main():
    fails = []
    d = tempfile.mkdtemp(prefix="dpoffice")
    from reportlab.pdfgen import canvas
    pdf = os.path.join(d, "a.pdf")
    c = canvas.Canvas(pdf)
    for i in range(3):
        c.drawString(72, 720, f"Page {i + 1} hello")
        c.showPage()
    c.save()
    r = office.render_pages(pdf, os.path.join(d, "img"), pages="2-3", max_pages=1)
    if r["total"] != 3 or len(r["pages"]) != 1 or r["pages"][0]["page"] != 2 or not r["more"]:
        fails.append(f"render pages: {r}")
    if not os.path.getsize(r["pages"][0]["path"]) or "Page 2" not in r["pages"][0]["text"]:
        fails.append("render image / text")
    import openpyxl
    wb = openpyxl.Workbook(); ws = wb.active
    ws["A1"] = 1; ws["B1"] = "=A1*2"; ws["C1"] = "=1/0"
    x = os.path.join(d, "f.xlsx"); wb.save(x)
    f = office.formula_check(x)
    if f["formulas"] != 2 or f["empty_count"] != 2 or f["error_count"] != 0:
        fails.append(f"unrecalculated: {f}")
    # a recalculated file stores values: fake one with cached values
    import zipfile
    z = zipfile.ZipFile(x); files = {n: z.read(n) for n in z.namelist()}; z.close()
    s = files["xl/worksheets/sheet1.xml"].decode()
    s = s.replace("<f>A1*2</f><v></v>", "<f>A1*2</f><v>2</v>").replace("<f>1/0</f><v></v>", '<f>1/0</f><v>#DIV/0!</v>')
    s = s.replace('<c r="C1"', '<c r="C1" t="e"', 1)
    files["xl/worksheets/sheet1.xml"] = s.encode()
    y = os.path.join(d, "g.xlsx")
    z = zipfile.ZipFile(y, "w"); [z.writestr(n, b) for n, b in files.items()]; z.close()
    g = office.formula_check(y)
    if g["error_count"] != 1 or g["errors"][0]["cell"] != "Sheet!C1" or g["errors"][0]["error"] != "#DIV/0!":
        fails.append(f"errors: {g}")
    for e in fails:
        print("FAIL", e)
    print("office:", "OK" if not fails else f"{len(fails)} failures")
    sys.exit(1 if fails else 0)


if __name__ == "__main__":
    main()
