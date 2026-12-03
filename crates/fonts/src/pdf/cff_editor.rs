//! CivilOps PDF: a simple font's bare CFF program (`/FontFile3` of subtype `Type1C`, ISO 32000-2
//! §9.9) as an OpenType font for the inline editor, so text being typed shows the page's own
//! glyphs at the PDF's own widths. Until 23.11.2026 the editor drew such fonts (common in
//! exported and third-party PDFs) with a stand-in face: the text changed face and spacing on the
//! first keystroke, though Apply kept the source font.
//!
//! Only the editor's font list reads this ([`super::editor_face_within`]); Apply and the other
//! engine paths keep [`super::embedded_sfnt`], which leaves bare CFF programs alone. A character
//! maps to a glyph only through the code Apply writes for it ([`super::Metrics::encode`]), so a
//! character Apply can't write in this font is left to the editor's stand-in face, as Apply
//! leaves it to a standard font.

use std::collections::{BTreeMap, HashMap};

use printcraft_cos::{Dict, Document, Object};
use skrifa::raw::ps::cff::{CffFontRef, Encoding};
use skrifa::raw::types::GlyphId;

use super::Metrics;

/// Programs with more glyphs are left to the stand-in face; a subset has a few hundred at most.
const MAX_GLYPHS: u32 = 4096;

/// The editor's OpenType copy of `cff`, the program of the simple font `font` (descriptor
/// `descriptor`, metrics `metrics`); `None` when it can't be read, no character Apply writes maps
/// to a glyph of it, or the copy doesn't read back as the editor's painter reads fonts.
pub(super) fn editor_sfnt(doc: &Document, font: &Dict, descriptor: &Dict, cff: &[u8], metrics: &Metrics) -> Option<Vec<u8>> {
    let program = CffFontRef::new_cff(cff, 0, None).ok()?;
    let glyphs = program.num_glyphs();
    if program.is_cid() || glyphs == 0 || glyphs > MAX_GLYPHS {
        return None;
    }
    let upem = u16::try_from(program.upem()).ok().filter(|u| (16..=16_384).contains(u))?;
    let lookup = GlyphLookup::new(doc, font, &program)?;
    let (mappings, advances) = character_glyphs(metrics, &lookup, glyphs, upem);
    if mappings.is_empty() {
        return None;
    }
    let tables = Tables { cff, upem, mappings: &mappings, advances: &advances, vertical: Vertical::of(doc, descriptor, metrics, upem) };
    let bytes = tables.build()?;
    usable(&bytes, &mappings, upem).then_some(bytes)
}

/// Which glyph of the program a code selects: the one the PDF's `/Differences` or named base
/// encoding names, else the program's own encoding's (ISO 32000-2 §9.6.5.2).
struct GlyphLookup<'a> {
    by_name: HashMap<&'a [u8], u32>,
    /// What each glyph name means, read as [`super::glyph_text`] reads `/Differences` names.
    by_char: HashMap<char, u32>,
    differences: HashMap<u8, Vec<u8>>,
    base: Option<&'static [u32; 256]>,
    builtin: Option<Encoding<'a>>,
}

impl<'a> GlyphLookup<'a> {
    fn new(doc: &Document, font: &Dict, program: &CffFontRef<'a>) -> Option<Self> {
        let (mut by_name, mut by_char) = (HashMap::new(), HashMap::new());
        for (gid, sid) in program.charset()?.iter().take(MAX_GLYPHS as usize) {
            let Some(name) = program.string(sid) else { continue };
            by_name.entry(name).or_insert(gid.to_u32());
            if let Some(ch) = std::str::from_utf8(name).ok().and_then(super::glyph_text).as_deref().and_then(super::only_char) {
                by_char.entry(ch).or_insert(gid.to_u32());
            }
        }
        let encoding = font.get(b"Encoding").map(|e| doc.resolve(e));
        let (base, differences) = match encoding.as_deref() {
            Some(Object::Name(name)) => (base_table(name), HashMap::new()),
            Some(Object::Dict(d)) => (d.name(b"BaseEncoding").and_then(base_table), differences(doc, d)),
            _ => (None, HashMap::new()),
        };
        Some(Self { by_name, by_char, differences, base, builtin: program.encoding() })
    }

    fn glyph(&self, code: u8) -> Option<u32> {
        if let Some(name) = self.differences.get(&code) {
            return self.by_name.get(name.as_slice()).copied();
        }
        let Some(table) = self.base else { return self.builtin.as_ref()?.map(code).map(GlyphId::to_u32) };
        let ch = char::from_u32(*table.get(usize::from(code))?).filter(|c| *c != '\0')?;
        // The glyph whose name means the base encoding's character there: the glyph names the
        // table stands for (ISO 32000-2 Annex D), read the same way.
        self.by_char.get(&ch).copied()
    }
}

/// A named base encoding's table; MacExpert and unknown names have none here, as in
/// [`super::Metrics`], and their codes take the program's own encoding.
fn base_table(name: &[u8]) -> Option<&'static [u32; 256]> {
    match name {
        b"WinAnsiEncoding" => Some(&crate::encodings::WIN_ANSI),
        b"MacRomanEncoding" => Some(&crate::encodings::MAC_ROMAN),
        b"StandardEncoding" => Some(&crate::encodings::STANDARD),
        _ => None,
    }
}

/// The glyph names an encoding dictionary's `/Differences` gives single-byte codes.
fn differences(doc: &Document, encoding: &Dict) -> HashMap<u8, Vec<u8>> {
    let mut out = HashMap::new();
    let Some(items) = encoding.get(b"Differences").map(|d| doc.resolve(d)).and_then(|d| d.as_array().cloned()) else { return out };
    let mut code: Option<u8> = None;
    for item in items.iter().take(1024) {
        match item {
            Object::Int(n) => code = u8::try_from(*n).ok(),
            Object::Name(name) => {
                if let Some(c) = code {
                    out.insert(c, name.to_vec());
                }
                code = code.and_then(|c| c.checked_add(1));
            }
            _ => {}
        }
    }
    out
}

/// Each character Apply writes with a code of this font, mapped to that code's glyph, and each
/// glyph's advance from the PDF's `/Widths` (font units): what Apply lays the text out with.
fn character_glyphs(metrics: &Metrics, lookup: &GlyphLookup<'_>, glyphs: u32, upem: u16) -> (BTreeMap<u32, u32>, Vec<u16>) {
    let mut mappings = BTreeMap::new();
    let mut advances: Vec<Option<u16>> = vec![None; glyphs as usize];
    for code in 0..=u8::MAX {
        let Some(ch) = metrics.text_of(u32::from(code)).as_deref().and_then(super::only_char) else { continue };
        let mut utf8 = [0_u8; 4];
        if metrics.encode(ch.encode_utf8(&mut utf8)).as_deref() != Some([code].as_slice()) {
            continue;
        }
        let Some(gid) = lookup.glyph(code).filter(|g| *g != 0 && *g < glyphs) else { continue };
        mappings.entry(u32::from(ch)).or_insert(gid);
        let width = (metrics.width(u32::from(code)) * f64::from(upem)).round();
        if let Some(slot) = advances.get_mut(gid as usize)
            && slot.is_none()
            && width.is_finite()
        {
            // Clamped to the u16 range first: the cast can't truncate.
            *slot = Some(width.clamp(0.0, f64::from(u16::MAX)) as u16);
        }
    }
    (mappings, advances.into_iter().map(Option::unwrap_or_default).collect())
}

/// Ascent, descent (negative) and the font's box, in font units.
struct Vertical {
    ascent: i16,
    descent: i16,
    bbox: [i16; 4],
}

impl Vertical {
    fn of(doc: &Document, descriptor: &Dict, metrics: &Metrics, upem: u16) -> Self {
        let unit = |v: f64| (v * f64::from(upem)).round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
        let (ascent, descent) = (unit(metrics.ascent), unit(-metrics.descent.abs()));
        // `/FontBBox` is in glyph space, a thousandth of an em for a Type 1 font.
        let bbox = match super::nums(doc, descriptor.get(b"FontBBox")).as_slice() {
            [a, b, c, d] => [unit(a / 1000.0), unit(b / 1000.0), unit(c / 1000.0), unit(d / 1000.0)],
            _ => [0, descent, unit(1.0), ascent],
        };
        Self { ascent, descent, bbox }
    }
}

struct Tables<'a> {
    cff: &'a [u8],
    upem: u16,
    mappings: &'a BTreeMap<u32, u32>,
    advances: &'a [u16],
    vertical: Vertical,
}

impl Tables<'_> {
    /// The font: an `OTTO` table directory over `CFF `, `cmap`, `head`, `hhea`, `hmtx`, `maxp`
    /// and `post` (sorted by tag, as readers binary-search it).
    fn build(&self) -> Option<Vec<u8>> {
        let glyphs = u16::try_from(self.advances.len()).ok()?;
        let tables: [(&[u8; 4], Vec<u8>); 7] = [
            (b"CFF ", self.cff.to_vec()),
            (b"cmap", cmap(self.mappings)?),
            (b"head", self.head()),
            (b"hhea", self.hhea(glyphs)),
            (b"hmtx", self.advances.iter().flat_map(|w| [w.to_be_bytes(), [0, 0]]).flatten().collect()),
            (b"maxp", [0x0000_5000_u32.to_be_bytes().as_slice(), &glyphs.to_be_bytes()].concat()),
            (b"post", self.post()),
        ];
        sfnt(&tables)
    }

    fn head(&self) -> Vec<u8> {
        let mut t = Vec::with_capacity(54);
        t.extend_from_slice(&0x0001_0000_u32.to_be_bytes()); // version 1.0
        t.extend_from_slice(&0x0001_0000_u32.to_be_bytes()); // fontRevision
        t.extend_from_slice(&0_u32.to_be_bytes()); // checksumAdjustment, set by `sfnt`
        t.extend_from_slice(&0x5F0F_3CF5_u32.to_be_bytes()); // magicNumber
        t.extend_from_slice(&0x0003_u16.to_be_bytes()); // flags: baseline and left side bearing at 0
        t.extend_from_slice(&self.upem.to_be_bytes());
        t.extend_from_slice(&[0; 16]); // created, modified
        for v in self.vertical.bbox {
            t.extend_from_slice(&v.to_be_bytes());
        }
        t.extend_from_slice(&0_u16.to_be_bytes()); // macStyle
        t.extend_from_slice(&8_u16.to_be_bytes()); // lowestRecPPEM
        t.extend_from_slice(&2_i16.to_be_bytes()); // fontDirectionHint
        t.extend_from_slice(&[0; 4]); // indexToLocFormat, glyphDataFormat
        t
    }

    fn hhea(&self, glyphs: u16) -> Vec<u8> {
        let mut t = Vec::with_capacity(36);
        t.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        t.extend_from_slice(&self.vertical.ascent.to_be_bytes());
        t.extend_from_slice(&self.vertical.descent.to_be_bytes());
        t.extend_from_slice(&0_i16.to_be_bytes()); // lineGap
        t.extend_from_slice(&self.advances.iter().copied().max().unwrap_or(0).to_be_bytes());
        t.extend_from_slice(&[0; 4]); // minLeftSideBearing, minRightSideBearing
        t.extend_from_slice(&self.vertical.bbox[2].to_be_bytes()); // xMaxExtent
        t.extend_from_slice(&1_i16.to_be_bytes()); // caretSlopeRise
        t.extend_from_slice(&[0; 14]); // caretSlopeRun, caretOffset, 4 reserved, metricDataFormat
        t.extend_from_slice(&glyphs.to_be_bytes()); // numberOfHMetrics
        t
    }

    fn post(&self) -> Vec<u8> {
        let mut t = Vec::with_capacity(32);
        t.extend_from_slice(&0x0003_0000_u32.to_be_bytes()); // version 3: names in the CFF charset
        t.extend_from_slice(&[0; 4]); // italicAngle
        // underlinePosition and underlineThickness: a tenth and a twentieth of an em (upem ≤ 16 384).
        t.extend_from_slice(&(-i16::try_from(self.upem / 10).unwrap_or(0)).to_be_bytes());
        t.extend_from_slice(&(self.upem / 20).to_be_bytes());
        t.extend_from_slice(&[0; 20]); // isFixedPitch, memory hints
        t
    }
}

/// A format 12 `cmap` (Windows, Unicode full repertoire) with one group per character.
fn cmap(mappings: &BTreeMap<u32, u32>) -> Option<Vec<u8>> {
    let groups = u32::try_from(mappings.len()).ok()?;
    let mut t = Vec::with_capacity(28 + mappings.len() * 12);
    t.extend_from_slice(&[0, 0, 0, 1, 0, 3, 0, 10, 0, 0, 0, 12, 0, 12, 0, 0]);
    t.extend_from_slice(&groups.checked_mul(12)?.checked_add(16)?.to_be_bytes());
    t.extend_from_slice(&0_u32.to_be_bytes());
    t.extend_from_slice(&groups.to_be_bytes());
    for (&ch, &gid) in mappings {
        t.extend_from_slice(&ch.to_be_bytes());
        t.extend_from_slice(&ch.to_be_bytes());
        t.extend_from_slice(&gid.to_be_bytes());
    }
    Some(t)
}

fn checksum(data: &[u8]) -> u32 {
    data.chunks(4).fold(0_u32, |sum, c| {
        let mut word = [0; 4];
        for (a, b) in word.iter_mut().zip(c) {
            *a = *b;
        }
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

/// An OpenType file of `tables`, given sorted by tag, each padded to four bytes, with the
/// `head` table's whole-file checksum adjustment.
fn sfnt(tables: &[(&[u8; 4], Vec<u8>)]) -> Option<Vec<u8>> {
    let count = u16::try_from(tables.len()).ok().filter(|n| *n > 0)?;
    let selector = u16::try_from(u16::BITS - 1 - count.leading_zeros()).ok()?;
    let range = (1_u16 << selector).checked_mul(16)?;
    let mut out = b"OTTO".to_vec();
    for v in [count, range, selector, count.checked_mul(16)?.checked_sub(range)?] {
        out.extend_from_slice(&v.to_be_bytes());
    }
    let mut offset = 12 + 16 * tables.len();
    let mut head = None;
    for (tag, data) in tables {
        out.extend_from_slice(*tag);
        out.extend_from_slice(&checksum(data).to_be_bytes());
        out.extend_from_slice(&u32::try_from(offset).ok()?.to_be_bytes());
        out.extend_from_slice(&u32::try_from(data.len()).ok()?.to_be_bytes());
        if *tag == b"head" {
            head = Some(offset);
        }
        offset = offset.checked_add(data.len().next_multiple_of(4))?;
    }
    for (_, data) in tables {
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    let adjustment = 0xB1B0_AFBA_u32.wrapping_sub(checksum(&out));
    out.get_mut(head? + 8..head? + 12)?.copy_from_slice(&adjustment.to_be_bytes());
    Some(out)
}

/// Whether the editor's painter can use `bytes`: skrifa reads it as egui does, with `upem` units
/// per em, maps every character to its glyph and draws that glyph's outline.
fn usable(bytes: &[u8], mappings: &BTreeMap<u32, u32>, upem: u16) -> bool {
    use skrifa::MetadataProvider as _;
    use skrifa::instance::{LocationRef, Size};
    use skrifa::outline::DrawSettings;
    use skrifa::outline::pen::NullPen;
    let Ok(font) = skrifa::FontRef::new(bytes) else { return false };
    if font.metrics(Size::unscaled(), LocationRef::default()).units_per_em != upem {
        return false;
    }
    let (charmap, outlines) = (font.charmap(), font.outline_glyphs());
    mappings.iter().all(|(&ch, &gid)| {
        let gid = GlyphId::new(gid);
        charmap.map(ch) == Some(gid)
            && outlines.get(gid).is_some_and(|g| g.draw(DrawSettings::unhinted(Size::new(16.0), LocationRef::default()), &mut NullPen).is_ok())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The renderer's own bundled CFF face (no font file is added for the test).
    const CFF: &[u8] = include_bytes!("../../../../vendor/hayro-interpret/assets/FoxitSans.pfb");

    #[test]
    fn the_table_directory_is_sorted_and_checksummed() {
        let t: [(&[u8; 4], Vec<u8>); 2] = [(b"head", vec![0; 54]), (b"maxp", vec![0, 0, 0x50, 0, 0, 1])];
        let font = sfnt(&t).unwrap();
        assert_eq!(&font[..4], b"OTTO");
        assert_eq!(u16::from_be_bytes([font[4], font[5]]), 2);
        assert_eq!(checksum(&font), 0xB1B0_AFBA, "the whole file sums to the magic number");
        // Records by tag: head at 12, maxp at 28; head's data after the directory.
        assert_eq!(&font[12..16], b"head");
        assert_eq!(&font[28..32], b"maxp");
        assert_eq!(u32::from_be_bytes([font[20], font[21], font[22], font[23]]), 44);
        assert!(font.len().is_multiple_of(4));
    }

    #[test]
    fn a_bare_cff_program_reads_back_with_its_glyphs_and_the_pdf_widths() {
        let program = CffFontRef::new_cff(CFF, 0, None).unwrap();
        let names: HashMap<&[u8], u32> =
            program.charset().unwrap().iter().filter_map(|(g, sid)| program.string(sid).map(|n| (n, g.to_u32()))).collect();
        let (a, b) = (names[b"A".as_slice()], names[b"b".as_slice()]);
        let mappings = BTreeMap::from([(u32::from('A'), a), (u32::from('b'), b)]);
        let mut advances = vec![0_u16; program.num_glyphs() as usize];
        advances[a as usize] = 667;
        advances[b as usize] = 556;
        let vertical = Vertical { ascent: 718, descent: -207, bbox: [-166, -225, 1000, 931] };
        let tables = Tables { cff: CFF, upem: 1000, mappings: &mappings, advances: &advances, vertical };
        let font = tables.build().unwrap();
        assert!(usable(&font, &mappings, 1000));
        use skrifa::MetadataProvider as _;
        let face = skrifa::FontRef::new(&font).unwrap();
        let widths = face.glyph_metrics(skrifa::instance::Size::unscaled(), skrifa::instance::LocationRef::default());
        assert_eq!(widths.advance_width(GlyphId::new(a)), Some(667.0));
        assert_eq!(face.charmap().map('b'), Some(GlyphId::new(b)));
        assert_eq!(face.charmap().map('z'), None, "only the characters given are mapped");
    }

    /// A subset `ABCDEF+Helvetica` as exporters embed it: WinAnsi, a bare CFF program, `/Widths`
    /// for A..c with A wider than the program's own glyph and nothing for the codes in between.
    fn subset_font(doc: &mut Document) -> Dict {
        let mut file = Dict::new();
        file.set(b"Subtype".to_vec(), Object::name("Type1C"));
        let program = doc.add(Object::Stream(printcraft_cos::Stream::flate(file, CFF)));
        let mut descriptor = Dict::new();
        for (key, value) in [("Type", Object::name("FontDescriptor")), ("FontName", Object::name("ABCDEF+Helvetica")), ("Flags", Object::Int(32))] {
            descriptor.set(key.as_bytes().to_vec(), value);
        }
        for (key, value) in [("Ascent", 718), ("Descent", -207), ("CapHeight", 718), ("ItalicAngle", 0), ("StemV", 88)] {
            descriptor.set(key.as_bytes().to_vec(), Object::Int(value));
        }
        descriptor.set(b"FontBBox".to_vec(), Object::Array([-166, -225, 1000, 931].map(Object::Int).to_vec()));
        descriptor.set(b"FontFile3".to_vec(), Object::Ref(program));
        let descriptor = doc.add(Object::Dict(descriptor));
        // Codes 65 (A) to 99 (c): A, b and c have widths, the subset has no other glyph.
        let mut widths = vec![Object::Int(0); 35];
        widths[0] = Object::Int(700);
        widths[33] = Object::Int(556);
        widths[34] = Object::Int(500);
        let mut font = Dict::new();
        for (key, value) in [
            ("Type", Object::name("Font")),
            ("Subtype", Object::name("Type1")),
            ("BaseFont", Object::name("ABCDEF+Helvetica")),
            ("Encoding", Object::name("WinAnsiEncoding")),
            ("FirstChar", Object::Int(65)),
            ("LastChar", Object::Int(99)),
            ("Widths", Object::Array(widths)),
            ("FontDescriptor", Object::Ref(descriptor)),
        ] {
            font.set(key.as_bytes().to_vec(), value);
        }
        font
    }

    /// CivilOps PDF 23.11.2026: the editor draws a bare CFF subset with the page's own glyphs at
    /// the PDF's widths; a code the subset has no glyph for is left to the stand-in face, as Apply
    /// leaves it to a standard font, and Apply's own reading of the font is unchanged.
    #[test]
    fn a_bare_cff_subset_is_the_editors_face_with_the_pdf_widths() {
        use skrifa::MetadataProvider as _;
        let mut doc = Document::new_empty();
        let font = subset_font(&mut doc);
        let bytes =
            super::super::editor_face_within(&doc, &font, &mut printcraft_cos::DecodeBudget::new(usize::MAX, 0)).expect("listed for the editor");
        let face = skrifa::FontRef::new(&bytes).unwrap();
        let program = CffFontRef::new_cff(CFF, 0, None).unwrap();
        let charset = program.charset().unwrap();
        let glyph = |name: &[u8]| charset.iter().find(|(_, sid)| program.string(*sid) == Some(name)).map(|(g, _)| g);
        assert_eq!(face.charmap().map('A'), glyph(b"A"), "the code's own glyph");
        assert_eq!(face.charmap().map('c'), glyph(b"c"));
        let widths = face.glyph_metrics(skrifa::instance::Size::unscaled(), skrifa::instance::LocationRef::default());
        assert_eq!(widths.advance_width(glyph(b"A").unwrap()), Some(700.0), "the PDF's width, not the program's");
        assert_eq!(face.charmap().map('Z'), None, "the subset has no Z: Apply can't write it in this font either");
        assert!(super::super::embedded_sfnt(&doc, &font).is_none(), "Apply and the engine still see no sfnt program");
    }
}
