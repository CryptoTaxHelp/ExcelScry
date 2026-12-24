"""Generate sample OpenDocument documents and OKF files for ExcelScry.

The ODF packages are written by hand so the readers meet XML of the shape
LibreOffice writes: an `.odt` with a skipped title heading, formatted spans,
links (one deliberately unsafe), nested lists, a spanned table, a raster image
and a page break; an `.odp` with three slides, a title placeholder, notes that
must not be shown and an empty appendix; and an `.odg` with two drawing pages,
a package image and a missing image that produces a warning. The OKF bundle
and standalone concept carry the frontmatter, links, Markdown shapes and raw
HTML the viewer has to handle safely.

Run from the repository root:  python scripts/make_document_samples.py
"""

from __future__ import annotations

import pathlib
import struct
import zipfile
import zlib
from xml.sax.saxutils import escape

ROOT = pathlib.Path(__file__).resolve().parent.parent
SAMPLES = ROOT / "samples"
BUNDLE = SAMPLES / "OKF-bundle"

NS = (
    'xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" '
    'xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" '
    'xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" '
    'xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" '
    'xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" '
    'xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0" '
    'xmlns:xlink="http://www.w3.org/1999/xlink" '
    'xmlns:dc="http://purl.org/dc/elements/1.1/" '
    'xmlns:meta="urn:oasis:names:tc:opendocument:xmlns:meta:1.0" '
    'xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" '
    'xmlns:presentation="urn:oasis:names:tc:opendocument:xmlns:presentation:1.0" '
    'office:version="1.2"'
)

TEXT_STYLES = """<office:automatic-styles>
  <style:style style:name="TBold" style:family="text"><style:text-properties fo:font-weight="bold"/></style:style>
  <style:style style:name="TEm" style:family="text"><style:text-properties fo:font-style="italic"/></style:style>
  <style:style style:name="TUnder" style:family="text"><style:text-properties style:text-underline-style="solid" style:text-underline-width="auto"/></style:style>
  <style:style style:name="TStrike" style:family="text"><style:text-properties style:text-line-through-style="solid"/></style:style>
  <style:style style:name="THighlight" style:family="text"><style:text-properties fo:background-color="#fff3b0"/></style:style>
  <style:style style:name="TLink" style:family="text"><style:text-properties fo:color="#0563c1" style:text-underline-style="solid"/></style:style>
  <style:style style:name="TSup" style:family="text"><style:text-properties style:text-position="super 58%"/></style:style>
  <style:style style:name="TSub" style:family="text"><style:text-properties style:text-position="sub 58%"/></style:style>
  <style:style style:name="PCenter" style:family="paragraph"><style:paragraph-properties fo:text-align="center"/></style:style>
  <text:list-style style:name="LBullet">
    <text:list-level-style-bullet text:level="1" text:bullet-char="•"/>
    <text:list-level-style-bullet text:level="2" text:bullet-char="◦"/>
  </text:list-style>
  <text:list-style style:name="LNumber">
    <text:list-level-style-number text:level="1" style:num-suffix="."/>
  </text:list-style>
</office:automatic-styles>"""


def png_gradient(width: int = 96, height: int = 32) -> bytes:
    """A small RGB gradient PNG, built with zlib alone."""
    rows = []
    for _ in range(height):
        row = bytearray([0])
        for x in range(width):
            t = x / max(1, width - 1)
            row.extend((int(176 - 110 * t), int(204 - 84 * t), int(238 - 44 * t)))
        rows.append(bytes(row))
    raw = b"".join(rows)

    def chunk(tag: bytes, data: bytes) -> bytes:
        return (
            struct.pack(">I", len(data))
            + tag
            + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(raw, 9))
        + chunk(b"IEND", b"")
    )


def meta_xml(fields: dict[str, str]) -> str:
    parts = ["<office:meta>"]
    for tag, value in fields.items():
        parts.append(f"<{tag}>{escape(value)}</{tag}>")
    parts.append("</office:meta>")
    return (
        '<?xml version="1.0" encoding="UTF-8"?>'
        f'<office:document-meta xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" '
        f'xmlns:dc="http://purl.org/dc/elements/1.1/" '
        f'xmlns:meta="urn:oasis:names:tc:opendocument:xmlns:meta:1.0" office:version="1.2">'
        + "".join(parts)
        + "</office:document-meta>"
    )


def manifest_xml(mimetype: str, pictures: list[str]) -> str:
    entries = [
        f'<manifest:file-entry manifest:full-path="/" manifest:version="1.2" manifest:media-type="{mimetype}"/>',
        '<manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/>',
        '<manifest:file-entry manifest:full-path="styles.xml" manifest:media-type="text/xml"/>',
        '<manifest:file-entry manifest:full-path="meta.xml" manifest:media-type="text/xml"/>',
    ]
    for picture in pictures:
        entries.append(
            f'<manifest:file-entry manifest:full-path="{picture}" manifest:media-type="image/png"/>'
        )
    return (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.2">'
        + "".join(entries)
        + "</manifest:manifest>"
    )


def write_odf(
    path: pathlib.Path,
    mimetype: str,
    body: str,
    meta: str,
    pictures: dict[str, bytes],
) -> None:
    content = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        f"<office:document-content {NS}>{TEXT_STYLES}"
        f"<office:body>{body}</office:body></office:document-content>"
    )
    styles = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        f"<office:document-styles {NS}><office:styles/>"
        "<office:automatic-styles/></office:document-styles>"
    )
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as package:
        package.writestr(
            zipfile.ZipInfo("mimetype"), mimetype, compress_type=zipfile.ZIP_STORED
        )
        package.writestr("content.xml", content)
        package.writestr("styles.xml", styles)
        package.writestr("meta.xml", meta)
        package.writestr(
            "META-INF/manifest.xml", manifest_xml(mimetype, sorted(pictures))
        )
        for name, data in pictures.items():
            package.writestr(name, data)
    print(f"wrote {path.relative_to(ROOT)} ({path.stat().st_size} bytes)")


def write_odt(picture: bytes) -> None:
    body = """
<office:text>
 <text:h text:outline-level="1">Quarterly review</text:h>
 <text:p>Revenue grew <text:span text:style-name="TBold">18%</text:span> while costs <text:span text:style-name="TEm">held flat</text:span>. Read the <text:a xlink:href="https://example.com/report" text:style-name="TLink">full report</text:a>, check the <text:a xlink:href="javascript:alert(1)">script link</text:a>, and ask x<text:span text:style-name="TSup">2</text:span><text:span text:style-name="TSub">i</text:span>.</text:p>
 <text:h text:outline-level="2">Highlights</text:h>
 <text:list text:style-name="LBullet">
  <text:list-item><text:p>Two new regions opened (<text:span text:style-name="TUnder">North and South</text:span>)</text:p>
   <text:list><text:list-item><text:p><text:span text:style-name="TStrike">Old target</text:span> replaced by the new plan</text:p></text:list-item></text:list>
  </text:list-item>
 </text:list>
 <text:list text:style-name="LNumber">
  <text:list-item><text:p>Ship the desktop reader</text:p></text:list-item>
  <text:list-item><text:p>Publish release notes</text:p></text:list-item>
 </text:list>
 <table:table table:name="Sales">
  <table:table-row><table:table-cell table:number-columns-spanned="3" table:number-rows-spanned="1"><text:p><text:span text:style-name="TBold">Sales by region</text:span></text:p></table:table-cell><table:covered-table-cell/><table:covered-table-cell/></table:table-row>
  <table:table-row><table:table-cell><text:p><text:span text:style-name="TBold">Region</text:span></text:p></table:table-cell><table:table-cell><text:p><text:span text:style-name="TBold">Revenue</text:span></text:p></table:table-cell><table:table-cell><text:p><text:span text:style-name="TBold">Change</text:span></text:p></table:table-cell></table:table-row>
  <table:table-row><table:table-cell table:number-rows-spanned="2"><text:p>North</text:p></table:table-cell><table:table-cell><text:p>$120,000</text:p></table:table-cell><table:table-cell><text:p>+18%</text:p></table:table-cell></table:table-row>
  <table:table-row><table:covered-table-cell/><table:table-cell><text:p>$98,400</text:p></table:table-cell><table:table-cell><text:p>+11%</text:p></table:table-cell></table:table-row>
 </table:table>
 <text:p><draw:frame draw:name="Quarterly growth" svg:width="6cm" svg:height="2.2cm"><draw:image xlink:href="Pictures/growth.png" xlink:type="simple" xlink:show="embed" xlink:actuate="onLoad"/></draw:frame></text:p>
 <text:soft-page-break/>
 <text:p>Line one<text:line-break/>Line two with a tab:<text:tab/>indented</text:p>
</office:text>"""
    meta = meta_xml(
        {
            "dc:title": "Quarterly review",
            "dc:subject": "Northwind Analytics · Q4 2026",
            "meta:initial-creator": "Mira Chen",
            "meta:keyword": "review, revenue, plans",
            "dc:description": "Numbers for the Q4 planning meeting.",
            "meta:creation-date": "2026-12-15T08:05:00",
            "dc:date": "2026-12-18T09:30:00",
            "meta:generator": "ExcelScry sample generator",
        }
    )
    write_odf(
        SAMPLES / "ExcelScry-sample.odt",
        "application/vnd.oasis.opendocument.text",
        body,
        meta,
        {"Pictures/growth.png": picture},
    )


def write_odp(picture: bytes) -> None:
    body = """
<office:presentation>
 <draw:page draw:name="Overview">
  <draw:frame svg:width="20cm" svg:height="2.5cm" presentation:class="title"><draw:text-box><text:p>Product roadmap</text:p></draw:text-box></draw:frame>
  <draw:frame svg:width="20cm" svg:height="14cm"><draw:text-box>
   <text:p text:style-name="PCenter">Everything planned for <text:span text:style-name="TBold">2027</text:span>, in one deck.</text:p>
   <text:list text:style-name="LBullet">
    <text:list-item><text:p>Ship the document reader</text:p></text:list-item>
    <text:list-item><text:p>Publish <text:span text:style-name="TUnder">OKF bundles</text:span></text:p></text:list-item>
   </text:list>
   <text:p><draw:frame draw:name="Roadmap timeline" svg:width="8cm" svg:height="2.6cm"><draw:image xlink:href="Pictures/roadmap.png" xlink:type="simple" xlink:show="embed" xlink:actuate="onLoad"/></draw:frame></text:p>
  </draw:text-box></draw:frame>
  <presentation:notes><draw:frame><draw:text-box><text:p>Speaker notes are not part of the slide.</text:p></draw:text-box></draw:frame></presentation:notes>
 </draw:page>
 <draw:page draw:name="Milestones">
  <draw:frame svg:width="20cm" svg:height="14cm"><draw:text-box>
   <text:h text:outline-level="2">Milestones</text:h>
   <table:table table:name="Plan">
    <table:table-row><table:table-cell><text:p>Quarter</text:p></table:table-cell><table:table-cell><text:p>Theme</text:p></table:table-cell><table:table-cell><text:p>Status</text:p></table:table-cell></table:table-row>
    <table:table-row><table:table-cell><text:p>Q1</text:p></table:table-cell><table:table-cell><text:p>Readers</text:p></table:table-cell><table:table-cell><text:p><text:span text:style-name="TEm">Planned</text:span></text:p></table:table-cell></table:table-row>
    <table:table-row><table:table-cell><text:p>Q2</text:p></table:table-cell><table:table-cell><text:p>Editing</text:p></table:table-cell><table:table-cell><text:p>TBD</text:p></table:table-cell></table:table-row>
   </table:table>
   <text:soft-page-break/>
  </draw:text-box></draw:frame>
 </draw:page>
 <draw:page draw:name="Appendix"/>
</office:presentation>"""
    meta = meta_xml(
        {
            "dc:title": "Product roadmap",
            "meta:initial-creator": "Mira Chen",
            "dc:date": "2026-12-20T14:15:00",
            "meta:generator": "ExcelScry sample generator",
        }
    )
    write_odf(
        SAMPLES / "ExcelScry-sample.odp",
        "application/vnd.oasis.opendocument.presentation",
        body,
        meta,
        {"Pictures/roadmap.png": picture},
    )


def write_odg(picture: bytes) -> None:
    body = """
<office:drawing>
 <draw:page draw:name="Canvas">
  <draw:frame svg:width="20cm" svg:height="4cm"><draw:text-box><text:p>Sources enter at the left and leave as <text:span text:style-name="THighlight">safe JSON</text:span>.</text:p></draw:text-box></draw:frame>
  <draw:frame draw:name="Pipeline diagram" svg:width="7cm" svg:height="2.2cm"><draw:image xlink:href="Pictures/pipeline.png" xlink:type="simple" xlink:show="embed" xlink:actuate="onLoad"/></draw:frame>
  <text:soft-page-break/>
 </draw:page>
 <draw:page draw:name="Legend">
  <draw:frame draw:name="External legend"><draw:image xlink:href="https://example.com/legend.png"/></draw:frame>
  <draw:frame draw:name="Missing legend"><draw:image xlink:href="Pictures/missing.png"/></draw:frame>
  <draw:frame svg:width="20cm" svg:height="3cm"><draw:text-box><text:p>External images are never loaded.</text:p></draw:text-box></draw:frame>
 </draw:page>
</office:drawing>"""
    meta = meta_xml(
        {
            "dc:title": "Architecture sketch",
            "dc:subject": "Reader pipeline",
            "meta:initial-creator": "h3rb",
            "dc:date": "2026-12-21T11:40:00",
            "meta:generator": "ExcelScry sample generator",
        }
    )
    write_odf(
        SAMPLES / "ExcelScry-sample.odg",
        "application/vnd.oasis.opendocument.graphics",
        body,
        meta,
        {"Pictures/pipeline.png": picture},
    )


OKF_FILES = {
    "index.md": """---
okf_version: "0.3"
title: Field handbook
description: How the team records what it knows.
license: CC-BY-4.0
---

Welcome to the **field handbook**, a bundle of interlinked concepts.

Start with [Alpha concept](concepts/alpha.md), then [Beta concept](concepts/beta.md).
A [missing concept](concepts/gamma.md) is not in this bundle. Read the
[public spec](https://example.com/okf), an [inert script link](javascript:alert(1)),
or [jump to the checklist](#checklist).

## Concepts at a glance

- *Notes*: [Alpha concept](concepts/alpha.md)
- **Procedures**:
  - [Beta concept](concepts/beta.md)

3. Read the index
4. Follow the links

| Concept | Type | Links |
| :------ | :--: | ----: |
| [Alpha](concepts/alpha.md) | `note` | 2 |
| [Beta](concepts/beta.md) | `procedure` | 1 |

```yaml
okf_version: "0.3"
```

> A bundle is a folder of Markdown files, nothing more.

![diagram](assets/diagram.png)

Raw HTML stays visible: <span class="x">inline</span>

```html
<b>not rendered</b>
```

A footnote[^1] and a task list:

- [x] Draft the index
- [ ] Publish the bundle
- [ ] Archive the drafts

~~Old wording~~ was replaced.

Line one  
line two after a hard break.

[^1]: Footnote text lives at the bottom.

## Checklist

- Follow every link
- Keep the bundle in version control

---

<!-- comment: kept as text -->
""",
    "log.md": """# Change log

## 2026-12-24

- Created [Alpha concept](concepts/alpha.md) and [Beta concept](concepts/beta.md).
- Added the [index](index.md).
""",
    "concepts/alpha.md": """---
type: note
title: Alpha concept
description: The first idea in the handbook.
tags: [intro, basics]
status: active
draft: false
weight: 3
owner:
  name: Mira Chen
  team: Analytics
  roles:
    - editor
    - reviewer
---

Back to the [index](../index.md) or on to [Beta concept](beta.md).

## Working notes

Use `type: note` for a short observation, with *emphasis* and **strong** text.
""",
    "concepts/beta.md": """---
type: procedure
title: Beta concept
description: How a procedure is laid out.
tags:
  - howto
  - process
---

# Beta concept

## Steps

1. Read the [Alpha concept](alpha.md).
2. Collect the inputs.
3. Record the result in [the index](../index.md).

> Keep every step short enough to follow without asking.

The [change log](../log.md) records edits, and [a missing page](gamma.md) is broken.
""",
    "notes/loose.md": """---
title: Loose note
---

# Loose note

This Markdown file sits in the bundle but has no `type`, so it is shown under
*Other Markdown* rather than counted as a concept.

Return to [the index](../index.md).
""",
    "assets/diagram.png": None,
}

STANDALONE = """---
type: note
title: Standalone note
tags: [single]
related:
  - label: Alpha
    href: alpha.md
  - label: Beta
    href: beta.md
---

This single Markdown file opens without a bundle. It links to a
[missing page](missing.md) and to [the OKF site](https://example.com/okf).

## Local notes

Only external links leave the app.
"""


def write_okf(picture: bytes) -> None:
    for relative, text in OKF_FILES.items():
        path = BUNDLE / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        if text is None:
            path.write_bytes(picture)
        else:
            path.write_text(text, encoding="utf-8", newline="\n")
    standalone = SAMPLES / "Standalone-note.md"
    standalone.write_text(STANDALONE, encoding="utf-8", newline="\n")
    for path in [standalone, *(BUNDLE / rel for rel in OKF_FILES)]:
        print(f"wrote {path.relative_to(ROOT)} ({path.stat().st_size} bytes)")


def main() -> None:
    SAMPLES.mkdir(parents=True, exist_ok=True)
    picture = png_gradient()
    write_odt(picture)
    write_odp(picture)
    write_odg(picture)
    write_okf(picture)


if __name__ == "__main__":
    main()
