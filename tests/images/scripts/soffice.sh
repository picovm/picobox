# LibreOffice, headless, converts as an assistant's tools do: a page to a
# Word document to a PDF, and a CSV to a spreadsheet and back.
cd /tmp
printf '<h1>Report</h1><p>Sales rose 6 by 7.</p>' > r.html
printf 'item,n\nx,6\ny,7\n' > t.csv
soffice --headless --convert-to docx:"MS Word 2007 XML" r.html >/dev/null 2>&1
soffice --headless --convert-to pdf r.docx >/dev/null 2>&1
soffice --headless --convert-to xlsx t.csv >/dev/null 2>&1
mv t.csv t0.csv
soffice --headless --convert-to csv t.xlsx >/dev/null 2>&1
python3 -c "import zipfile, re; print(re.findall(r'<w:t>([^<]*)', zipfile.ZipFile('r.docx').read('word/document.xml').decode()))"
head -c 8 r.pdf; echo; qpdf --show-npages r.pdf
cat t.csv
