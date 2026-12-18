from math import sin, tau
from pathlib import Path

from fontTools.fontBuilder import FontBuilder
from fontTools.pens.ttGlyphPen import TTGlyphPen


HERE = Path(__file__).resolve().parent
WIDTH = 600
PHASES = 12
BASE = 0xECA0


def level(phase):
    angle = tau * (phase % PHASES) / PHASES
    return 4 + 1.75 * sin(angle) + 0.24 * sin(2 * angle)


def glyph(phase, filled):
    pen = TTGlyphPen(None)
    floor = -100
    points = [round(floor + 111 * level(phase - 1 + i / 6)) for i in range(13)]
    controls = [round(2 * mid - (a + b) / 2)
                for a, mid, b in zip(points[::2], points[1::2], points[2::2])]

    def ribbon(offset, thickness=None):
        pen.moveTo((0, points[0] - offset))
        for i, control in enumerate(controls):
            pen.qCurveTo((100 * i + 50, control - offset),
                         (100 * i + 100, points[2 * i + 2] - offset))
        if thickness is None:
            pen.lineTo((WIDTH, floor))
            pen.lineTo((0, floor))
        else:
            pen.lineTo((WIDTH, points[-1] - thickness))
            for i in reversed(range(6)):
                pen.qCurveTo((100 * i + 50, controls[i] - thickness),
                             (100 * i, points[2 * i] - thickness))
        pen.closePath()

    if filled:
        ribbon(0, 70)
        ribbon(128)
    else:
        ribbon(0)
    return pen.glyph()


def build():
    glyphs = {name: TTGlyphPen(None).glyph() for name in ('.notdef', 'space')}
    cmap = {32: 'space'}
    for index in range(2):
        for phase in range(PHASES):
            code = BASE + index * PHASES + phase
            key = f'uni{code:04X}'
            cmap[code] = key
            glyphs[key] = glyph(phase, index == 0)
    chars = ', '.join(repr(chr(0x2580 + round(level(p)))) for p in range(PHASES))
    rust = f'pub(super) const WAVE: [char; {PHASES}] = [{chars}];\n'
    fb = FontBuilder(1000, isTTF=True)
    fb.setupGlyphOrder(list(glyphs))
    fb.setupCharacterMap(cmap)
    fb.setupGlyf(glyphs)
    fb.setupHorizontalMetrics({key: (WIDTH, 0) for key in glyphs})
    fb.setupHorizontalHeader(ascent=800, descent=-200)
    fb.setupNameTable(dict(familyName='OmniCrawl Wave', styleName='Regular',
                           fullName='OmniCrawl Wave', psName='OmniCrawlWave-Regular',
                           uniqueFontIdentifier='OmniCrawl Wave Regular 1.100', version='Version 1.100'))
    fb.setupOS2(sTypoAscender=800, sTypoDescender=-200, usWinAscent=800, usWinDescent=200,
                version=4, fsSelection=0xC0, fsType=0, xAvgCharWidth=WIDTH)
    fb.setupPost(isFixedPitch=1)
    fb.font['head'].fontRevision = 1.1
    fb.font['head'].created = fb.font['head'].modified = 3786912000
    fb.font.recalcTimestamp = False
    fb.save(str(HERE / 'OmniCrawlWave.ttf'))
    (HERE / 'wave_bitmap.rs').write_bytes(rust.encode('utf-8'))


if __name__ == '__main__':
    build()
