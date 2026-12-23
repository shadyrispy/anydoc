#!/usr/bin/env python3
"""Regenerate the direct-extraction PDF fixtures under tests/direct-fixtures/.

These live outside tests/fixtures/ on purpose: the corpus snapshot harness
walks every file there, while these are only inputs for the image-frontend
path assertions. Run from the repository root:

    python3 tests/gen_direct_fixtures.py

Requires Pillow (JPEG EXIF and JPEG 2000 encoding); the PDF assembly itself is
plain stdlib.
"""

from __future__ import annotations

import io
import zlib
from pathlib import Path

from PIL import Image


OUT = Path(__file__).resolve().parent / "direct-fixtures"


class Doc:
    def __init__(self) -> None:
        self.objects: list[bytes | None] = []

    def reserve(self) -> int:
        self.objects.append(None)
        return len(self.objects)

    def add(self, body: bytes) -> int:
        self.objects.append(body)
        return len(self.objects)

    def set(self, number: int, body: bytes) -> None:
        self.objects[number - 1] = body

    def write(self, root: int) -> bytes:
        assert all(body is not None for body in self.objects)
        out = bytearray(b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n")
        offsets = []
        for number, body in enumerate(self.objects, 1):
            offsets.append(len(out))
            out += f"{number} 0 obj\n".encode() + body + b"\nendobj\n"
        xref = len(out)
        out += f"xref\n0 {len(self.objects) + 1}\n".encode()
        out += b"0000000000 65535 f \n"
        for offset in offsets:
            out += f"{offset:010} 00000 n \n".encode()
        out += (
            f"trailer\n<< /Size {len(self.objects) + 1} /Root {root} 0 R >>\n"
            f"startxref\n{xref}\n%%EOF\n"
        ).encode()
        return bytes(out)


def stream(extra: str, data: bytes) -> bytes:
    return f"<< {extra} /Length {len(data)} >>\nstream\n".encode() + data + b"\nendstream"


def image_dict(width: int, height: int, extra: str) -> str:
    return (
        f"/Type /XObject /Subtype /Image /Width {width} /Height {height} "
        f"/BitsPerComponent 8 {extra}"
    )


def two_tone(width: int, height: int) -> Image.Image:
    image = Image.new("RGB", (width, height))
    pixels = image.load()
    for y in range(height):
        for x in range(width):
            pixels[x, y] = (220, 20, 20) if x < width // 2 else (20, 20, 220)
    return image


def page(doc: Doc, width: float, height: float, content: str, xobjects: dict[str, int],
         font: bool = False) -> tuple[int, int, int, int]:
    catalog = doc.reserve()
    pages = doc.reserve()
    page_object = doc.reserve()
    content_id = doc.add(stream("", content.encode()))
    font_id = doc.add(
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
    ) if font else 0
    resources = "/XObject << " + " ".join(
        f"/{name} {number} 0 R" for name, number in xobjects.items()
    ) + " >>"
    if font:
        resources += f" /Font << /F1 {font_id} 0 R >>"
    doc.set(
        page_object,
        (
            f"<< /Type /Page /Parent {pages} 0 R "
            f"/MediaBox [0 0 {width} {height}] "
            f"/Resources << {resources} >> "
            f"/Contents {content_id} 0 R >>"
        ).encode(),
    )
    doc.set(
        pages,
        f"<< /Type /Pages /Kids [{page_object} 0 R] /Count 1 >>".encode(),
    )
    doc.set(catalog, f"<< /Type /Catalog /Pages {pages} 0 R >>".encode())
    return catalog, pages, page_object, content_id


def save(name: str, data: bytes) -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / name).write_bytes(data)
    print(f"wrote {name}: {len(data)} bytes")


def jpeg_exif6() -> bytes:
    image = two_tone(220, 264)
    exif = Image.Exif()
    exif[0x0112] = 6
    buffer = io.BytesIO()
    image.save(buffer, format="JPEG", quality=95, exif=exif)
    data = buffer.getvalue()
    assert Image.open(io.BytesIO(data)).getexif().get(0x0112) == 6

    doc = Doc()
    image_id = doc.add(stream(image_dict(220, 264, "/ColorSpace /DeviceRGB /Filter /DCTDecode"), data))
    root, *_ = page(doc, 72, 72, "q 72 0 0 72 0 0 cm /Im0 Do Q", {"Im0": image_id})
    return doc.write(root)


def jpx(valid: bool) -> bytes:
    image = two_tone(220, 264)
    buffer = io.BytesIO()
    image.save(buffer, format="JPEG2000", irreversible=False)
    data = buffer.getvalue()
    assert data.startswith(b"\x00\x00\x00\x0cjP  ")
    if not valid:
        data = data[: len(data) // 3]

    doc = Doc()
    image_id = doc.add(
        stream(image_dict(220, 264, "/ColorSpace /DeviceRGB /Filter /JPXDecode"), data)
    )
    root, *_ = page(doc, 72, 72, "q 72 0 0 72 0 0 cm /Im0 Do Q", {"Im0": image_id})
    return doc.write(root)


def gray_flate(decode: list[int] | None = None) -> bytes:
    raw = bytes([150]) * (220 * 264)
    doc = Doc()
    extra = "/ColorSpace /DeviceGray /Filter /FlateDecode"
    if decode is not None:
        extra += " /Decode [" + " ".join(str(value) for value in decode) + "]"
    image_id = doc.add(stream(image_dict(220, 264, extra), zlib.compress(raw)))
    root, *_ = page(doc, 72, 72, "q 72 0 0 72 0 0 cm /Im0 Do Q", {"Im0": image_id})
    return doc.write(root)


def icc_gray() -> bytes:
    raw = bytes([150]) * (220 * 264)
    doc = Doc()
    catalog = doc.reserve()
    pages = doc.reserve()
    page_object = doc.reserve()
    content_id = doc.add(stream("", b"q 72 0 0 72 0 0 cm /Im0 Do Q"))
    # Invalid profile body: pdfium falls back to /Alternate. The direct path
    # only needs /N 1 to recognise the colour space it must not copy.
    profile = doc.add(stream("/N 1 /Alternate /DeviceGray", bytes(128)))
    image_id = doc.add(
        stream(
            image_dict(
                220,
                264,
                f"/ColorSpace [/ICCBased {profile} 0 R] /Filter /FlateDecode /Decode [1 0]",
            ),
            zlib.compress(raw),
        )
    )
    doc.set(
        page_object,
        (
            f"<< /Type /Page /Parent {pages} 0 R /MediaBox [0 0 72 72] "
            f"/Resources << /XObject << /Im0 {image_id} 0 R >> >> "
            f"/Contents {content_id} 0 R >>"
        ).encode(),
    )
    doc.set(pages, f"<< /Type /Pages /Kids [{page_object} 0 R] /Count 1 >>".encode())
    doc.set(catalog, f"<< /Type /Catalog /Pages {pages} 0 R >>".encode())
    return doc.write(catalog)


def half_page_text() -> bytes:
    raw = bytes([200]) * (600 * 300)
    doc = Doc()
    catalog = doc.reserve()
    pages = doc.reserve()
    page_object = doc.reserve()
    content = (
        "q 200 0 0 100 0 100 cm /Im0 Do Q\n"
        "BT /F1 8 Tf 3 Tr 3 3 Td (hidden scan layer) Tj ET\n"
    ).encode()
    content_id = doc.add(stream("", content))
    font_id = doc.add(
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
    )
    image_id = doc.add(
        stream(image_dict(600, 300, "/ColorSpace /DeviceGray /Filter /FlateDecode"),
               zlib.compress(raw))
    )
    doc.set(
        page_object,
        (
            f"<< /Type /Page /Parent {pages} 0 R /MediaBox [0 0 200 200] "
            f"/Resources << /XObject << /Im0 {image_id} 0 R >> "
            f"/Font << /F1 {font_id} 0 R >> >> "
            f"/Contents {content_id} 0 R >>"
        ).encode(),
    )
    doc.set(pages, f"<< /Type /Pages /Kids [{page_object} 0 R] /Count 1 >>".encode())
    doc.set(catalog, f"<< /Type /Catalog /Pages {pages} 0 R >>".encode())
    return doc.write(catalog)


def multi_image() -> bytes:
    raw = bytes([120]) * (600 * 300)
    doc = Doc()
    catalog = doc.reserve()
    pages = doc.reserve()
    page_object = doc.reserve()
    content = (
        "q 200 0 0 100 0 100 cm /Im0 Do Q\n"
        "q 200 0 0 100 0 0 cm /Im1 Do Q\n"
    ).encode()
    content_id = doc.add(stream("", content))
    first = doc.add(
        stream(image_dict(600, 300, "/ColorSpace /DeviceGray /Filter /FlateDecode"),
               zlib.compress(raw))
    )
    second = doc.add(
        stream(image_dict(600, 300, "/ColorSpace /DeviceGray /Filter /FlateDecode"),
               zlib.compress(raw))
    )
    doc.set(
        page_object,
        (
            f"<< /Type /Page /Parent {pages} 0 R /MediaBox [0 0 200 200] "
            f"/Resources << /XObject << /Im0 {first} 0 R /Im1 {second} 0 R >> >> "
            f"/Contents {content_id} 0 R >>"
        ).encode(),
    )
    doc.set(pages, f"<< /Type /Pages /Kids [{page_object} 0 R] /Count 1 >>".encode())
    doc.set(catalog, f"<< /Type /Catalog /Pages {pages} 0 R >>".encode())
    return doc.write(catalog)


def low_dpi() -> bytes:
    raw = bytes([90]) * (200 * 283)
    doc = Doc()
    image_id = doc.add(
        stream(image_dict(200, 283, "/ColorSpace /DeviceGray /Filter /FlateDecode"),
               zlib.compress(raw))
    )
    root, *_ = page(
        doc, 595, 842, "q 595 0 0 842 0 0 cm /Im0 Do Q", {"Im0": image_id}
    )
    return doc.write(root)


def main() -> None:
    save("jpeg-exif6.pdf", jpeg_exif6())
    save("jpx.pdf", jpx(valid=True))
    save("jpx-corrupt.pdf", jpx(valid=False))
    save("gray-flate.pdf", gray_flate())
    save("gray-decode.pdf", gray_flate([1, 0]))
    save("icc-gray.pdf", icc_gray())
    save("half-page-text.pdf", half_page_text())
    save("multi-image.pdf", multi_image())
    save("low-dpi.pdf", low_dpi())


if __name__ == "__main__":
    main()
