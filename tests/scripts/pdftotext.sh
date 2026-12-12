# pdftotext (poppler) reads a PDF's text and its info.
cat > /tmp/a.pdf <<'EOF'
%PDF-1.4
1 0 obj
<< /Type /Catalog /Pages 2 0 R >>
endobj
2 0 obj
<< /Type /Pages /Kids [3 0 R] /Count 1 >>
endobj
3 0 obj
<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>
endobj
4 0 obj
<< /Length 100 >>
stream
BT /F1 24 Tf 72 720 Td (Invoice 42: total 6 x 7) Tj ET
BT /F1 12 Tf 72 690 Td (Due 2026-10-20) Tj ET
endstream
endobj
5 0 obj
<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>
endobj
xref
0 6
0000000000 65535 f 
0000000009 00000 n 
0000000058 00000 n 
0000000115 00000 n 
0000000241 00000 n 
0000000392 00000 n 
trailer
<< /Size 6 /Root 1 0 R >>
startxref
462
%%EOF
EOF
pdftotext -layout /tmp/a.pdf -
pdfinfo /tmp/a.pdf | grep -E '^(Pages|Page size)'
