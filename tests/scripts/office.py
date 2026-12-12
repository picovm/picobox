# An assistant writes a Word document and a spreadsheet, then reads them back.
import docx, openpyxl

d = docx.Document()
d.add_heading("Report", 1)
d.add_paragraph("Sales rose 6 by 7.")
t = d.add_table(rows=2, cols=2)
t.cell(0, 0).text, t.cell(1, 1).text = "a", "b"
d.save("/tmp/r.docx")
d = docx.Document("/tmp/r.docx")
print([p.text for p in d.paragraphs], [c.text for c in d.tables[0]._cells])

wb = openpyxl.Workbook()
ws = wb.active
ws.append(["item", "n"])
ws.append(["x", 6])
ws.append(["y", 7])
ws["C1"] = "=B2*B3"
wb.save("/tmp/r.xlsx")
ws = openpyxl.load_workbook("/tmp/r.xlsx").active
print(list(ws.values))
