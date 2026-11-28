"""生成 `omnicrawl.ico`：品牌水滴剪影，多尺寸、32 位 DIB 帧。

托盘只以 `SM_CXSMICON` 出现（16/20/24 px），形状据此设计：左侧圆体 + 一条从圆面
切线出发、收窄到右上方的尾；尾巴在 16 px 下仍有 2 px 左右的实心宽度，不会断成点。
笔画用设计稿的强调色 #d9ad58；不依赖任务栏底色（Windows 不会替图标反色）。

帧一律写成 32 位 DIB（而不是 PNG）：PNG 帧的尺寸支持依赖 shell 的实现细节，DIB 是
任何版本都能喂给 `CreateIconFromResourceEx` 的形状；AND mask 全零，透明度只由 alpha
决定（32 位帧的既有约定）。

用法：python make_tray_icon.py
"""

import math
import struct
from pathlib import Path

from PIL import Image, ImageDraw

SUPERSAMPLE = 4
MASTER = 1024
INK = (217, 173, 88, 255)
CLEAR = (0, 0, 0, 0)

CENTER = (0.355, 0.620)
RADIUS = 0.285
UPPER_DEG = -65
LOWER_DEG = 50
TIP = (0.955, 0.330)
UPPER_PULL = 0.18
LOWER_PULL = 0.18

SIZES = [16, 20, 24, 32, 40, 48, 64]


def bezier(p0, p1, p2, p3, steps=160):
    out = []
    for i in range(steps + 1):
        t = i / steps
        u = 1 - t
        out.append((
            u**3 * p0[0] + 3 * u**2 * t * p1[0] + 3 * u * t**2 * p2[0] + t**3 * p3[0],
            u**3 * p0[1] + 3 * u**2 * t * p1[1] + 3 * u * t**2 * p2[1] + t**3 * p3[1],
        ))
    return out


def arc(center, radius, a0, a1, steps=260):
    return [
        (center[0] + radius * math.cos(math.radians(a0 + (a1 - a0) * i / steps)),
         center[1] + radius * math.sin(math.radians(a0 + (a1 - a0) * i / steps)))
        for i in range(steps + 1)
    ]


def tangent(deg):
    a = math.radians(deg)
    return (math.sin(a), -math.cos(a))


def silhouette():
    cx, cy = CENTER
    upper = (cx + RADIUS * math.cos(math.radians(UPPER_DEG)),
             cy + RADIUS * math.sin(math.radians(UPPER_DEG)))
    lower = (cx + RADIUS * math.cos(math.radians(LOWER_DEG)),
             cy + RADIUS * math.sin(math.radians(LOWER_DEG)))
    # 圆周从接尾上点沿角度递减绕左侧走到接尾下点；右上方那段楔形由尾巴取代。
    points = arc((cx, cy), RADIUS, UPPER_DEG, LOWER_DEG - 360)
    # 下缘：接尾下点沿圆面切线出发，收向尾尖。
    tl = tangent(LOWER_DEG)
    lower_c1 = (lower[0] + tl[0] * LOWER_PULL, lower[1] + tl[1] * LOWER_PULL)
    lower_c2 = (TIP[0] - 0.30, TIP[1] + 0.18)
    points += bezier(lower, lower_c1, lower_c2, TIP)[1:]
    # 上缘：尾尖回到接尾上点，落点同样沿切线方向，衔接处不留折角。
    tu = tangent(UPPER_DEG)
    upper_c2 = (upper[0] - tu[0] * UPPER_PULL, upper[1] - tu[1] * UPPER_PULL)
    upper_c1 = (TIP[0] - 0.10, TIP[1] - 0.10)
    points += bezier(TIP, upper_c1, upper_c2, upper)[1:]
    return points


def render(size=MASTER):
    scale = size * SUPERSAMPLE
    canvas = Image.new("RGBA", (scale, scale), CLEAR)
    ImageDraw.Draw(canvas).polygon(
        [(x * scale, y * scale) for x, y in silhouette()], fill=INK)
    return canvas.resize((size, size), Image.LANCZOS)


def dib_frame(image):
    """32 位 DIB：BITMAPINFOHEADER + 自下而上的 BGRA + 全零 AND mask。"""
    width, height = image.size
    pixels = image.load()
    header = struct.pack(
        "<IiiHHIIiiII",
        40, width, height * 2, 1, 32, 0,
        width * height * 4 + (((width + 31) // 32) * 4) * height,
        0, 0, 0, 0,
    )
    body = bytearray()
    for y in range(height - 1, -1, -1):
        for x in range(width):
            r, g, b, a = pixels[x, y]
            body += bytes((b, g, r, a))
    mask_row = ((width + 31) // 32) * 4
    body += bytes(mask_row * height)
    return header + bytes(body)


def write_ico(path, frames):
    header = struct.pack("<HHH", 0, 1, len(frames))
    blobs = [dib_frame(f) for f in frames]
    offset = len(header) + 16 * len(frames)
    entries = bytearray()
    for frame, blob in zip(frames, blobs):
        side = frame.size[0]
        entries += struct.pack(
            "<BBBBHHII",
            side if side < 256 else 0, side if side < 256 else 0,
            0, 0, 1, 32, len(blob), offset,
        )
        offset += len(blob)
    path.write_bytes(header + bytes(entries) + b"".join(blobs))


def main():
    here = Path(__file__).resolve().parent
    master = render()
    frames = [master.resize((s, s), Image.LANCZOS) for s in SIZES]
    write_ico(here / "omnicrawl.ico", frames)
    preview = here.parents[3] / ".omnicrawl" / ".agent_tmp" / "images"
    if preview.is_dir():
        frames[0].resize((256, 256), Image.NEAREST).save(preview / "tray-16px.png")
        master.resize((256, 256), Image.LANCZOS).save(preview / "tray-master.png")


if __name__ == "__main__":
    main()