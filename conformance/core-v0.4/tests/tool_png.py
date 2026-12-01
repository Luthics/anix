"""Small deterministic PNG fixtures and an independent header/first-pixel reader."""
from pathlib import Path
import struct
import zlib


PNG = b"\x89PNG\r\n\x1a\n"
MEDIA_FIXTURES = Path(__file__).resolve().parents[3] / "tests/fixtures/media"


def solid_png(width, height, rgb):
    def chunk(kind, data):
        body = kind + data
        return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body))

    pixels = (b"\x00" + bytes(rgb) * width) * height
    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return PNG + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(pixels)) + chunk(b"IEND", b"")


def png_shape_and_corner(raw):
    if not raw.startswith(PNG):
        raise ValueError("expected PNG signature")
    width, height, depth, color, _, _, interlaced = struct.unpack_from(">IIBBBBB", raw, 16)
    if depth != 8 or color not in (2, 6) or interlaced:
        raise ValueError(f"expected noninterlaced 8-bit RGB(A), got depth={depth}, color={color}, interlace={interlaced}")
    pieces = []
    pos = len(PNG)
    while pos < len(raw):
        size, name = struct.unpack_from(">I4s", raw, pos)
        if name == b"IDAT":
            pieces.append(raw[pos + 8:pos + 8 + size])
        pos += size + 12
    # The corner has no left or previous-row neighbors under any PNG filter.
    first_row = zlib.decompress(b"".join(pieces))
    return (width, height), tuple(first_row[1:4])


def track_aview_png(test, path):
    image = Path(path)
    test.assertEqual(image.parent, Path("/tmp"))
    test.assertRegex(image.name, r"^aview_[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\.png$")
    test.addCleanup(image.unlink, missing_ok=True)
    return image
