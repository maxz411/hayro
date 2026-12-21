import pikepdf, re, sys
# Run with `uv run --with pikepdf python make.py .` from this folder.
out = sys.argv[1]
def base():
    content = b"0 0 0 rg 20 90 160 20 re f"
    objs = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << >> /Annots [6 0 R 7 0 R] >>",
        b"<< /Length %d >>\nstream\n" % len(content) + content + b"\nendstream",
        b"<< /Producer (test) >>",
        b"<< /Type /Annot /Subtype /Highlight /Rect [20 120 100 140] /P 3 0 R /C [1 0 0] /T (Ada) /Contents (Seen by Ada) /F 4 /QuadPoints [20 140 100 140 20 120 100 120] /Popup 7 0 R >>",
        b"<< /Type /Annot /Subtype /Popup /Rect [100 100 200 140] /Parent 6 0 R >>",
    ]
    o = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n"; offs = []
    for i, b in enumerate(objs):
        offs.append(len(o)); o += b"%d 0 obj\n" % (i + 1) + b + b"\nendobj\n"
    x = len(o)
    o += b"xref\n0 %d\n0000000000 65535 f\r\n" % (len(objs) + 1)
    for a in offs: o += b"%010d 00000 n\r\n" % a
    o += b"trailer\n<< /Size %d /Root 1 0 R /Info 5 0 R >>\nstartxref\n%d\n%%%%EOF\n" % (len(objs) + 1, x)
    return o
open(f"{out}/plain.pdf", "wb").write(base())
P = pikepdf.Permissions
variants = {
    "rc4_40": dict(R=2, metadata=False, aes=False), "rc4_128": dict(R=3, metadata=False, aes=False), "rc4_128_v4": dict(R=4, aes=False, metadata=False),
    "aes_128": dict(R=4, aes=True), "aes_256_r5": dict(R=5), "aes_256": dict(R=6),
}
for name, kw in variants.items():
    with pikepdf.open(f"{out}/plain.pdf") as pdf:
        try:
            pdf.save(f"{out}/{name}.pdf", encryption=pikepdf.Encryption(owner="owner", user="user", **kw), static_id=True)
        except Exception as e:
            print(name, "failed", e)
with pikepdf.open(f"{out}/plain.pdf") as pdf:
    pdf.save(f"{out}/aes_128_objstm.pdf", encryption=pikepdf.Encryption(owner="owner", user="user", R=4, aes=True),
             object_stream_mode=pikepdf.ObjectStreamMode.generate, static_id=True)
with pikepdf.open(f"{out}/plain.pdf") as pdf:
    pdf.save(f"{out}/no_annotating.pdf", encryption=pikepdf.Encryption(owner="owner", user="", R=6, allow=P(modify_annotation=False)), static_id=True)

# The same file with its /ID written as literal strings of raw bytes, which
# readers must keep byte for byte: the key is derived from them.
data = open(f"{out}/rc4_128.pdf", "rb").read()
at = data.rindex(b"trailer")
hexes = re.findall(rb"<([0-9A-Fa-f]+)>", data[at:data.index(b">>", data.index(b"/ID", at))])
literal = b"[" + b"".join(b"(" + bytes.fromhex(h.decode()).replace(b"\\", b"\\\\").replace(b"(", b"\\(").replace(b")", b"\\)").replace(b"\r", b"\\r").replace(b"\n", b"\\n") + b")" for h in hexes[:2]) + b"]"
tail = re.sub(rb"/ID\s*\[[^\]]*\]", lambda m: b"/ID " + literal, data[at:], count=1)
open(f"{out}/rc4_128_literal_id.pdf", "wb").write(data[:at] + tail)
