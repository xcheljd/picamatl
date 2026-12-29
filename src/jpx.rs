//! Pricing a JPEG 2000 payload before the decoder sees it.
//!
//! The decoder allocates by what the headers declare: a plane per codestream
//! component, a structure per tile, precinct and code block, and a copy per
//! palette or channel mapping. A few KB can ask for hundreds of gigabytes, so
//! the image's size alone is no bound. This reads just enough of the file to
//! accept the shapes real encoders write and decline everything else.

/// Most samples (pixels times components). The decoder needs about 13 bytes
/// for each; this admits a Letter page in colour at 600 dpi.
const MAX_SAMPLES: u64 = 102_000_000;
const MAX_TILES: u64 = 4096;
const MAX_TILE_PARTS: usize = 65_536;
const MAX_LAYERS: u16 = 64;
const MAX_LEVELS: u8 = 32;
/// Most precincts, over all tiles, components and resolution levels.
const MAX_PRECINCTS: u64 = 1 << 18;
/// Smallest code block area, as a power of two (16 x 16).
const MIN_BLOCK_EXP: u8 = 8;

/// Whether decoding `data` stays within the budgets above and gives the right
/// picture.
pub(crate) fn affordable(data: &[u8]) -> bool {
    codestream(data).and_then(check_codestream).is_some()
}

fn be16(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(d.get(at..at + 2)?.try_into().ok()?))
}

fn be32(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(d.get(at..at + 4)?.try_into().ok()?))
}

/// One JP2 box: its type, its content and what follows it.
fn next_box(d: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let (header, len) = match be32(d, 0)? {
        0 => (8, d.len()),
        1 => {
            let long = u64::from_be_bytes(d.get(8..16)?.try_into().ok()?);
            (16, usize::try_from(long).ok()?)
        }
        n => (8, n as usize),
    };
    Some((d.get(4..8)?, d.get(header..len)?, d.get(len..)?))
}

/// The bare codestream, or the only one in a JP2 file without a palette or a
/// channel mapping.
fn codestream(data: &[u8]) -> Option<&[u8]> {
    if data.starts_with(&[0xFF, 0x4F]) {
        return Some(data);
    }
    let mut found = None;
    let mut rest = data;
    while !rest.is_empty() {
        // Producers pad: junk after the codestream is not a box.
        let Some((kind, body, next)) = next_box(rest) else {
            break;
        };
        match kind {
            b"jp2h" => {
                let mut inner = body;
                while !inner.is_empty() {
                    let (kind, _, next) = next_box(inner)?;
                    if matches!(kind, b"pclr" | b"cmap") {
                        return None;
                    }
                    inner = next;
                }
            }
            b"jp2c" if found.replace(body).is_some() => return None,
            // Only valid inside `jp2h`.
            b"pclr" | b"cmap" => return None,
            _ => {}
        }
        rest = next;
    }
    found
}

fn check_codestream(d: &[u8]) -> Option<()> {
    // SOC, then SIZ.
    if be16(d, 0)? != 0xFF4F || be16(d, 2)? != 0xFF51 {
        return None;
    }
    let side = |at| be32(d, at).map(u64::from);
    let (x1, y1, x0, y0) = (side(8)?, side(12)?, side(16)?, side(20)?);
    let (tw, th, tx, ty) = (side(24)?, side(28)?, side(32)?, side(36)?);
    let components = u64::from(be16(d, 40)?);
    // One gray or three colour planes, plus alpha at most.
    if !(1..=4).contains(&components) || tw == 0 || th == 0 {
        return None;
    }
    // The decoder gets these wrong: an image that does not start at the origin
    // of its grid, or components of different sizes, as in chroma subsampling.
    // Each component has three bytes: depth, horizontal and vertical step.
    let steps = d.get(42..42 + 3 * components as usize)?;
    if (x0, y0) != (0, 0) || steps.chunks(3).any(|c| c[1..] != [1, 1]) {
        return None;
    }
    let samples = x1.checked_sub(x0)?.checked_mul(y1.checked_sub(y0)?)?;
    if samples.checked_mul(components)? > MAX_SAMPLES {
        return None;
    }
    let tiles = x1.checked_sub(tx)?.div_ceil(tw) * y1.checked_sub(ty)?.div_ceil(th);
    if tiles > MAX_TILES {
        return None;
    }

    let tile = Tile {
        width: tw.min(x1 - x0),
        height: th.min(y1 - y0),
        copies: tiles * components,
    };

    let mut at = 4 + usize::from(be16(d, 4)?);
    let mut coded = false;
    // Main header, up to the first tile part.
    loop {
        match be16(d, at)? {
            0xFF90 => break,
            0xFF52 => {
                check_coding_style(
                    d.get(at + 4..at + 2 + usize::from(be16(d, at + 2)?))?,
                    &tile,
                )?;
                coded = true;
            }
            marker => allowed(marker)?,
        }
        at += 2 + usize::from(be16(d, at + 2)?);
    }
    // Tile-part headers can restate everything the main header said.
    for _ in 0..MAX_TILE_PARTS {
        if be16(d, at) != Some(0xFF90) {
            // The end marker, padding, or a truncated file.
            return coded.then_some(());
        }
        let length = be32(d, at + 6)? as usize;
        let mut inner = at + 12;
        while be16(d, inner)? != 0xFF93 {
            let marker = be16(d, inner)?;
            if marker == 0xFF52 {
                return None;
            }
            allowed(marker)?;
            inner += 2 + usize::from(be16(d, inner + 2)?);
        }
        if length == 0 {
            return coded.then_some(());
        }
        if length < inner + 2 - at {
            return None;
        }
        at += length;
    }
    None
}

/// Declines per-component coding styles, progression changes and the
/// high-throughput extension, none of which PDF producers write.
fn allowed(marker: u16) -> Option<()> {
    (marker >= 0xFF01 && !matches!(marker, 0xFF50 | 0xFF53 | 0xFF5F)).then_some(())
}

/// The largest tile, and how many the decoder builds (one per component).
struct Tile {
    width: u64,
    height: u64,
    copies: u64,
}

/// The content of a COD segment.
fn check_coding_style(c: &[u8], tile: &Tile) -> Option<()> {
    let (style, layers, levels) = (*c.first()?, be16(c, 2)?, *c.get(5)?);
    let (block_w, block_h, block_style) = (*c.get(6)?, *c.get(7)?, *c.get(8)?);
    let block = block_w.checked_add(block_h)?.checked_add(4)?;
    if layers > MAX_LAYERS
        || levels > MAX_LEVELS
        || block_w > 8
        || block_h > 8
        || !(MIN_BLOCK_EXP..=12).contains(&block)
        || block_style & 0x40 != 0
    {
        return None;
    }
    if style & 1 != 0 {
        // One size per resolution level, the smallest image first. Encoders
        // halve it with the image, so only the total count says anything.
        let sizes = c.get(10..10 + usize::from(levels) + 1)?;
        let mut precincts = 0u64;
        for (level, size) in sizes.iter().enumerate() {
            let shrink = u32::from(levels) - level as u32;
            let across = |side: u64, exp: u8| side.div_ceil(1 << shrink).div_ceil(1 << exp) + 1;
            precincts += across(tile.width, size & 15) * across(tile.height, size >> 4);
        }
        if precincts.checked_mul(tile.copies)? > MAX_PRECINCTS {
            return None;
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A header-valid codestream; `cod` is the COD content.
    fn stream(w: u32, h: u32, tile: u32, comps: u16, cod: &[u8]) -> Vec<u8> {
        let mut v = vec![0xFF, 0x4F, 0xFF, 0x51];
        v.extend((38 + 3 * comps).to_be_bytes());
        v.extend([0, 0]);
        for n in [w, h, 0, 0, tile, tile, 0, 0] {
            v.extend(n.to_be_bytes());
        }
        v.extend(comps.to_be_bytes());
        for _ in 0..comps {
            v.extend([7, 1, 1]);
        }
        v.extend([0xFF, 0x52, 0, cod.len() as u8 + 2]);
        v.extend(cod);
        v.extend([0xFF, 0x90, 0, 10, 0, 0, 0, 0, 0, 14, 0, 1, 0xFF, 0x93]);
        v.extend([0xFF, 0xD9]);
        v
    }
    const COD: [u8; 10] = [0, 0, 0, 1, 1, 5, 4, 4, 0, 0];

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = (body.len() as u32 + 8).to_be_bytes().to_vec();
        v.extend(kind);
        v.extend(body);
        v
    }

    #[test]
    fn ordinary_shapes_are_affordable() {
        assert!(affordable(&stream(5100, 6600, 6600, 3, &COD)));
        assert!(affordable(&stream(5100, 6600, 256, 3, &COD)));
        // OpenJPEG halves the precincts along with the image.
        let halved = [
            1, 0, 0, 1, 1, 5, 4, 4, 0, 0, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77,
        ];
        assert!(affordable(&stream(1600, 1200, 1600, 3, &halved)));
        let jp2 = [
            boxed(b"jp2h", &boxed(b"ihdr", &[0; 14])),
            boxed(b"jp2c", &stream(100, 100, 100, 3, &COD)),
        ]
        .concat();
        assert!(affordable(&jp2));
    }

    #[test]
    fn everything_the_decoder_allocates_by_is_priced() {
        for (what, data) in [
            ("samples", stream(16000, 16000, 16000, 1, &COD)),
            ("components", stream(10, 10, 10, 2000, &COD)),
            ("tiles", stream(1000, 1000, 1, 1, &COD)),
            (
                "layers",
                stream(10, 10, 10, 1, &[0, 0, 1, 0, 1, 5, 4, 4, 0, 0]),
            ),
            (
                "blocks",
                stream(10, 10, 10, 1, &[0, 0, 0, 1, 1, 5, 0, 0, 0, 0]),
            ),
            (
                "precincts",
                stream(1000, 1000, 1000, 1, &[1, 0, 0, 1, 1, 0, 4, 4, 0, 0, 0]),
            ),
            ("truncated", stream(10, 10, 10, 1, &COD)[..60].to_vec()),
            ("not a codestream", b"nonsense".to_vec()),
        ] {
            assert!(!affordable(&data), "{what}");
        }
        for kind in [b"pclr", b"cmap"] {
            let jp2 = [
                boxed(b"jp2h", &boxed(kind, &[0; 4])),
                boxed(b"jp2c", &stream(100, 100, 100, 3, &COD)),
            ]
            .concat();
            assert!(!affordable(&jp2));
        }
    }

    #[test]
    fn shapes_the_decoder_gets_wrong_are_declined() {
        let good = stream(100, 100, 100, 3, &COD);
        // The offsets of the image, then the steps of the second component.
        for at in [19, 23, 46, 47] {
            let mut data = good.clone();
            data[at] += 1;
            assert!(!affordable(&data), "{at}");
        }
        assert!(affordable(&good));
    }

    #[test]
    fn a_tile_header_cannot_restate_the_coding_style() {
        let mut data = stream(10, 10, 10, 1, &COD);
        let sod = data.windows(2).position(|w| w == [0xFF, 0x93]).unwrap();
        let cod = [&[0xFF, 0x52, 0, 12][..], &COD].concat();
        data.splice(sod..sod, cod);
        assert!(!affordable(&data));
    }
}
