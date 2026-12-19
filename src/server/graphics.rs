//! Kitty graphics images drawn over the chrome, one look per agent state:
//! first those over a tab bar's rule, then those around a session list
//! entry. The comet runs along a working tab's rule in place of the
//! shimmer band, moved by pixels, its head in the middle of its tail at
//! rest and leading it at full pace. The jolt bends a blocked tab's rule
//! into a jagged line. The tide is a waiting tab's rule, a straight line
//! that two crossing waves swell and fade. The twinkle lights stars
//! beside a done tab's rule.
//!
//! A list entry's letters can't be redrawn, so its looks are a veil, an
//! image in the background color over the text that sinks the letters
//! into the background where it is opaque, and a glow, an image in the
//! status color under the text. The sheen is a veil clear along a slanted
//! glint that sweeps a working entry. The wash is a veil two crossing
//! waves thin and thicken over a waiting entry. The glow swells behind a
//! blocked entry.
//!
//! The dim is a veil over a whole unfocused window, deepening toward its
//! edges so the window reads as set back. A window is too large to send
//! an image of, so the dim is nine small ones: four corners at their own
//! size, four edge strips a pixel thick stretched along their edge, and a
//! single pixel stretched over the middle.

use std::fmt::Write as _;
use std::ops::Range;
use std::time::Duration;

use crate::server::{anim, pet};

type Rgb = (u8, u8, u8);

/// Cells of tail in all, and how many lie behind the head at rest and at
/// full pace.
const LENGTH: u16 = 14;
const BEHIND_AT_REST: f32 = 7.0;
const BEHIND_AT_PACE: f32 = 12.0;
/// How many places the head takes between the two.
pub const STEPS: u8 = 16;
/// Cells in one tile of a jolt's jagged line, and how many shapes of tile
/// there are to choose among.
const TILE: u16 = 16;
const SHAPES: u8 = 8;
/// A tide's two waves: each one's length in cells and the milliseconds it
/// takes to pass a point. The first travels right, the second left.
const WAVES: [(u16, u64); 2] = [(34, 7_000), (21, 10_000)];
/// Cells from one star's place to the next, and the milliseconds a star
/// spends on each of the `STAR_TURNS` parts of its cycle. It is lit for
/// the first two.
const STAR_GAP: u16 = 8;
pub const STAR_STEP: u64 = 140;
const STAR_TURNS: u64 = 8;
/// The longest entry a sheen sweeps, in cells, and the cells of veil its
/// image keeps either side of the glint so any stretch of the sweep can
/// be shown from it.
pub const ENTRY: u16 = 28;
const SHEEN_REACH: u16 = ENTRY + 11;
/// A wash's two waves, as `WAVES` but sized to an entry.
const WASHES: [(u16, u64); 2] = [(16, 7_000), (10, 10_000)];
/// Cells in a glow's image, and of those the cells over which each end
/// fades out. A glow is as strong as the copies of it laid together, up
/// to `GLOW_LAYERS`.
const GLOW_CELLS: u16 = ENTRY + 2 * GLOW_FADE;
const GLOW_FADE: u16 = 2;
pub const GLOW_LAYERS: u8 = 8;
/// Rows in the band along a dim's edges where it deepens, the share of a
/// window's color that shows through its middle and through its very
/// edge, and how many layers a dim fades in by.
pub const DIM_BAND: u16 = 2;
const DIM_MIDDLE: f32 = 0.70;
const DIM_EDGE: f32 = 0.38;
pub const DIM_LAYERS: u8 = 4;
/// The image ids these are transmitted under, one per color and look.
const FIRST_ID: u32 = 7_573_700;
const IMAGES: usize = 96;

/// What an image shows, besides its color.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Look {
    /// A comet with its head at this place along the tail, of `STEPS`.
    Comet(u8),
    /// A tile of jagged line in this shape, of `SHAPES`.
    Jolt(u8),
    /// One length of this wave, of `WAVES`.
    Tide(u8),
    /// A star, small or large.
    Star { large: bool },
    /// A veil with a glint in its middle.
    Sheen,
    /// One length of veil thinned by this wave, of `WASHES`.
    Wash(u8),
    /// One layer of a glow.
    Glow,
    /// A piece of a dim, whole or as one of the layers it fades in by.
    Dim { piece: Piece, whole: bool },
}

/// The pieces a dim is made of. A corner or an edge is named for the
/// sides of the window it lies along.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Piece {
    Corner {
        right: bool,
        bottom: bool,
    },
    /// The strip along the top or bottom.
    Level {
        bottom: bool,
    },
    /// The strip along the left or right.
    Upright {
        right: bool,
    },
    Middle,
}

/// What one rule shows, as the session's last frame left it.
#[derive(Clone, PartialEq, Debug)]
pub enum Graphic {
    Comet(Comet),
    Jolt(Jolt),
    Tide(Tide),
    Twinkle(Twinkle),
    Sheen(Sheen),
    Wash(Wash),
    Glow(Glow),
    Dim(Dim),
}

/// One unfocused window's dim.
#[derive(Clone, PartialEq, Debug)]
pub struct Dim {
    /// The window's first column and row, and its columns and rows.
    pub at: (u16, u16),
    pub size: (u16, u16),
    /// How many layers strong, of `DIM_LAYERS`.
    pub level: u8,
    /// The background the dim sinks the window into, darkened.
    pub color: Rgb,
}

/// One working entry's sheen.
#[derive(Clone, PartialEq, Debug)]
pub struct Sheen {
    pub row: u16,
    /// The entry's columns, which the glint sweeps.
    pub span: Range<u16>,
    /// The columns still showing the entry's own characters.
    pub runs: Vec<Range<u16>>,
    pub phase: f32,
    /// The background the veil sinks the letters into.
    pub bg: Rgb,
}

/// One waiting entry's wash.
#[derive(Clone, PartialEq, Debug)]
pub struct Wash {
    pub row: u16,
    pub span: Range<u16>,
    pub runs: Vec<Range<u16>>,
    /// Milliseconds on the clock the waves travel by.
    pub at: u64,
    pub bg: Rgb,
}

/// One blocked entry's glow.
#[derive(Clone, PartialEq, Debug)]
pub struct Glow {
    pub row: u16,
    pub span: Range<u16>,
    pub runs: Vec<Range<u16>>,
    /// How many layers strong, of `GLOW_LAYERS`.
    pub level: u8,
    pub color: Rgb,
}

/// One rule's comet, as the session's last frame left it.
#[derive(Clone, PartialEq, Debug)]
pub struct Comet {
    pub row: u16,
    /// The columns the rule's animation spans, which the head crosses.
    pub bar: Range<u16>,
    /// The columns still showing the rule's own characters.
    pub runs: Vec<Range<u16>>,
    pub phase: f32,
    /// The head's place along the tail, of `STEPS`: 0 the middle.
    pub lead: u8,
    pub color: Rgb,
}

/// One rule's jolt, as the session's last frame left it.
#[derive(Clone, PartialEq, Debug)]
pub struct Jolt {
    pub row: u16,
    /// The columns the rule left blank for the jagged line.
    pub runs: Vec<Range<u16>>,
    /// Which shake this is; each one bends the line anew.
    pub step: u64,
    pub color: Rgb,
}

/// One rule's tide, as the session's last frame left it.
#[derive(Clone, PartialEq, Debug)]
pub struct Tide {
    pub row: u16,
    /// The column the waves are measured from.
    pub start: u16,
    /// The columns the rule left blank for the line.
    pub runs: Vec<Range<u16>>,
    /// Milliseconds on the clock the waves travel by.
    pub at: u64,
    pub color: Rgb,
}

/// One rule's stars, as the session's last frame left it.
#[derive(Clone, PartialEq, Debug)]
pub struct Twinkle {
    pub row: u16,
    /// The columns the stars are scattered along.
    pub bar: Range<u16>,
    /// The columns still showing the rule's own characters.
    pub runs: Vec<Range<u16>>,
    /// How many `STAR_STEP`s the clock has counted.
    pub step: u64,
}

/// A window onto an image, placed over one run of rule.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Placement {
    image: u32,
    id: u32,
    row: u16,
    col: u16,
    /// The image's columns of pixels shown, and where they start.
    crop: u16,
    width: u16,
    height: u16,
    /// Pixels in from the left edge of the cell at `col`, and down from
    /// its top.
    inset: u16,
    drop: u16,
    /// Where it lies among the text and the other images.
    layer: Layer,
    /// The columns and rows it is stretched over, if it is.
    stretch: Option<(u16, u16)>,
}

/// Where an image lies, from the bottom up.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Layer {
    UnderText,
    OverText,
    /// Over the other images of a window, which a dim sets back with it.
    OverWindow,
}

/// Part of an image to show along a row: the pixels of the row it covers,
/// and the image's column shown at the first of them.
struct Stretch {
    image: u32,
    from: i32,
    to: i32,
    crop: i32,
}

/// What one client's terminal holds: the images sent and where they sit.
pub struct Drawn {
    /// Whether ids a previous server may have left behind are cleared.
    cleared: bool,
    cell: (u16, u16),
    images: [Option<(Rgb, Look)>; IMAGES],
    placed: Vec<Placement>,
}

impl Default for Drawn {
    fn default() -> Self {
        Self {
            cleared: false,
            cell: (0, 0),
            images: [None; IMAGES],
            placed: Vec::new(),
        }
    }
}

/// The head's place along the tail for a sweep at `pace`, from still at 0
/// to full at 1.
pub fn lead(pace: f32) -> u8 {
    (pace.clamp(0.0, 1.0) * f32::from(STEPS)).round() as u8
}

/// The image's size in pixels for a cell of `cw`×`ch` pixels.
fn size(look: Look, (cw, ch): (u16, u16)) -> (u16, u16) {
    match look {
        Look::Comet(_) => (LENGTH * cw, ch),
        Look::Jolt(_) => (TILE * cw, ch),
        Look::Tide(wave) => (WAVES[usize::from(wave)].0 * cw, ch),
        Look::Star { large } => {
            let side = star_side(large);
            (side, side)
        }
        Look::Sheen => (2 * SHEEN_REACH * cw, ch),
        Look::Wash(wave) => (WASHES[usize::from(wave)].0 * cw, ch),
        Look::Glow => (GLOW_CELLS * cw, ch),
        Look::Dim { piece, .. } => {
            let (bw, bh) = (dim_band_cols((cw, ch)) * cw, DIM_BAND * ch);
            match piece {
                Piece::Corner { .. } => (bw, bh),
                Piece::Level { .. } => (1, bh),
                Piece::Upright { .. } => (bw, 1),
                Piece::Middle => (1, 1),
            }
        }
    }
}

/// How many pixels of tail lie behind the head at `lead`.
fn behind(lead: u8, cw: u16) -> f32 {
    let t = f32::from(lead.min(STEPS)) / f32::from(STEPS);
    (BEHIND_AT_REST + (BEHIND_AT_PACE - BEHIND_AT_REST) * t) * f32::from(cw)
}

/// The comet as RGBA: a two-pixel line fading away from the head to each
/// end, inside a halo that swells around the head.
fn comet_rgba(color: Rgb, lead: u8, (cw, ch): (u16, u16)) -> Vec<u8> {
    let (width, height) = size(Look::Comet(lead), (cw, ch));
    let head = behind(lead, cw);
    let ahead = f32::from(width) - head;
    let (cw, center) = (f32::from(cw), f32::from(ch) / 2.0);
    let mut out = Vec::with_capacity(usize::from(width) * usize::from(height) * 4);
    for y in 0..height {
        let off = (f32::from(y) + 0.5 - center).abs();
        let line = if off <= 1.0 { 1.0 } else { 0.0 };
        let halo = 0.55 * (-(off / (0.28 * f32::from(ch))).powi(2)).exp();
        for x in 0..width {
            let x = f32::from(x);
            let along = if x <= head {
                (x / head).powf(2.2)
            } else {
                ((f32::from(width) - x) / ahead).powf(2.2)
            };
            let glow = (-((x - head) / (1.2 * cw)).powi(2)).exp();
            let alpha = along * f32::max(line, halo * (0.35 + 0.65 * glow));
            let white = 0.6 * glow * line;
            let ch = |c: u8| (f32::from(c) + (255.0 - f32::from(c)) * white) as u8;
            out.extend([
                ch(color.0),
                ch(color.1),
                ch(color.2),
                (alpha.clamp(0.0, 1.0) * 255.0) as u8,
            ]);
        }
    }
    out
}

/// A tile of jagged line as RGBA, in `color` throughout: straight strokes
/// between points scattered above and below the rule, which it meets at
/// both ends so that tiles join.
fn jolt_rgba(color: Rgb, shape: u8, (cw, ch): (u16, u16)) -> Vec<u8> {
    let (width, height) = size(Look::Jolt(shape), (cw, ch));
    let (w, mid) = (f32::from(width), f32::from(ch) / 2.0);
    // A xorshift stream per shape, so each is the same every time.
    let mut seed = 0x9e37_79b9_u32.wrapping_mul(u32::from(shape) + 1) | 1;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        (seed >> 8) as f32 / (1 << 24) as f32
    };
    let reach = 0.9 * (mid - 2.0).max(0.0);
    let mut points = vec![(0.0, 0.0)];
    loop {
        let x = points[points.len() - 1].0 + (0.5 + 1.4 * random()) * f32::from(cw);
        if x >= w - f32::from(cw) {
            break;
        }
        points.push((x, (2.0 * random() - 1.0) * reach));
    }
    points.push((w, 0.0));
    let mut out = vec![0; usize::from(width) * usize::from(height) * 4];
    let (mut at, mut last) = (0, 0.0);
    for x in 0..width {
        let fx = f32::from(x);
        while points[at + 1].0 < fx {
            at += 1;
        }
        let ((x0, y0), (x1, y1)) = (points[at], points[at + 1]);
        let y = y0 + (y1 - y0) * (fx - x0) / (x1 - x0);
        // Each column's stroke reaches back to the last one's height, so
        // a steep run stays unbroken.
        let (lo, hi) = (y.min(last) - 1.0, y.max(last) + 1.0);
        last = y;
        for py in 0..height {
            let off = f32::from(py) + 0.5 - mid;
            if (lo..=hi).contains(&off) {
                let i = (usize::from(py) * usize::from(width) + usize::from(x)) * 4;
                out[i..i + 4].copy_from_slice(&[color.0, color.1, color.2, 255]);
            }
        }
    }
    out
}

/// One length of a tide's wave as RGBA: half of a straight line, the
/// first wave's above the rule's middle and the second's below, swelling
/// and brightening toward the wave's crest. The two halves laid together
/// make a line whose thickness is the sum of both waves.
fn tide_rgba(color: Rgb, wave: u8, (cw, ch): (u16, u16)) -> Vec<u8> {
    let (width, height) = size(Look::Tide(wave), (cw, ch));
    let mid = f32::from(ch) / 2.0;
    let mut out = vec![0; usize::from(width) * usize::from(height) * 4];
    for x in 0..width {
        let turn = std::f32::consts::TAU * (f32::from(x) + 0.5) / f32::from(width);
        let swell = 0.5 + 0.5 * turn.sin();
        let (thick, alpha) = (0.6 + 0.9 * swell, 0.4 + 0.6 * swell);
        let (lo, hi) = if wave == 0 {
            (mid - thick, mid)
        } else {
            (mid, mid + thick)
        };
        for y in 0..height {
            // How much of this pixel the line covers softens its edge.
            let y0 = f32::from(y);
            let cover = (hi.min(y0 + 1.0) - lo.max(y0)).clamp(0.0, 1.0);
            if cover > 0.0 {
                let i = (usize::from(y) * usize::from(width) + usize::from(x)) * 4;
                let a = (alpha * cover * 255.0) as u8;
                out[i..i + 4].copy_from_slice(&[color.0, color.1, color.2, a]);
            }
        }
    }
    out
}

/// The pixels along one side of a star's image.
fn star_side(large: bool) -> u16 {
    if large { 5 } else { 3 }
}

/// A star as RGBA: a plus sign, the small one yellow and the large white
/// as the pet's sparkles are.
fn star_rgba(color: Rgb, large: bool) -> Vec<u8> {
    let side = usize::from(star_side(large));
    let mut out = vec![0; side * side * 4];
    for y in 0..side {
        for x in 0..side {
            if x == side / 2 || y == side / 2 {
                let i = (y * side + x) * 4;
                out[i..i + 4].copy_from_slice(&[color.0, color.1, color.2, 255]);
            }
        }
    }
    out
}

/// An image of `look`'s size in `color`, each pixel as opaque as `alpha`
/// says for its column and row, of 1.
fn shaded(color: Rgb, look: Look, cell: (u16, u16), alpha: impl Fn(f32, f32) -> f32) -> Vec<u8> {
    let (width, height) = size(look, cell);
    let mut out = Vec::with_capacity(usize::from(width) * usize::from(height) * 4);
    for y in 0..height {
        for x in 0..width {
            let a = alpha(f32::from(x) + 0.5, f32::from(y) + 0.5).clamp(0.0, 1.0);
            out.extend([color.0, color.1, color.2, (a * 255.0).round() as u8]);
        }
    }
    out
}

/// The sheen's veil as RGBA: half opaque, clearing along a line through
/// its middle that leans forward at the top, with a narrow core and a
/// wide skirt.
fn sheen_rgba(bg: Rgb, cell: (u16, u16)) -> Vec<u8> {
    let (center, mid, cw) = (
        f32::from(SHEEN_REACH * cell.0),
        f32::from(cell.1) / 2.0,
        f32::from(cell.0),
    );
    shaded(bg, Look::Sheen, cell, |x, y| {
        let off = (x - center) + 0.55 * (y - mid);
        let core = (-(off / (0.9 * cw)).powi(2)).exp();
        let skirt = 0.55 * (-(off / (4.5 * cw)).powi(2)).exp();
        0.5 - 0.5 * core.max(skirt)
    })
}

/// One length of a wash's veil as RGBA, clear at the wave's crest. Two
/// of them laid together leave the letters between half and all of their
/// color.
fn wash_rgba(bg: Rgb, wave: u8, cell: (u16, u16)) -> Vec<u8> {
    let (width, _) = size(Look::Wash(wave), cell);
    let through = std::f32::consts::FRAC_1_SQRT_2;
    shaded(bg, Look::Wash(wave), cell, |x, _| {
        let swell = 0.5 + 0.5 * (std::f32::consts::TAU * x / f32::from(width)).sin();
        (1.0 - through) * (1.0 - swell)
    })
}

/// One layer of glow as RGBA: a bar of `color` that fades out above,
/// below, and at each end. `GLOW_LAYERS` of them reach about a third
/// opaque.
fn glow_rgba(color: Rgb, (cw, ch): (u16, u16)) -> Vec<u8> {
    let (width, _) = size(Look::Glow, (cw, ch));
    let (width, fade, mid) = (
        f32::from(width),
        f32::from(GLOW_FADE * cw),
        f32::from(ch) / 2.0,
    );
    shaded(color, Look::Glow, (cw, ch), |x, y| {
        let end = (x.min(width - x) / fade).min(1.0);
        let off = (y - mid) / (0.45 * f32::from(ch));
        0.05 * end * (-off * off).exp()
    })
}

/// Columns in the band along a dim's sides, as wide as the band along
/// its top and bottom is deep.
pub fn dim_band_cols((cw, ch): (u16, u16)) -> u16 {
    (DIM_BAND * ch).div_ceil(cw.max(1))
}

/// A piece of a dim as RGBA: as opaque as its distance from the window's
/// nearest edge makes it, or, as a layer, as opaque as makes `DIM_LAYERS`
/// of them laid together come to that.
fn dim_rgba(color: Rgb, piece: Piece, whole: bool, cell: (u16, u16)) -> Vec<u8> {
    let look = Look::Dim { piece, whole };
    let (bw, bh) = (
        f32::from(dim_band_cols(cell) * cell.0),
        f32::from(DIM_BAND * cell.1),
    );
    let ch = f32::from(cell.1);
    shaded(color, look, cell, |x, y| {
        let across = |right: bool| if right { bw - x } else { x };
        let down = |bottom: bool| if bottom { bh - y } else { y };
        let depth = match piece {
            Piece::Corner { right, bottom } => Some(across(right).min(down(bottom))),
            Piece::Level { bottom } => Some(down(bottom)),
            Piece::Upright { right } => Some(across(right)),
            Piece::Middle => None,
        };
        let deepening = depth.map_or(0.0, |d| (-(d / (0.9 * ch)).powi(2)).exp());
        let opaque = (1.0 - DIM_MIDDLE) + (DIM_MIDDLE - DIM_EDGE) * deepening;
        if whole {
            opaque
        } else {
            1.0 - (1.0 - opaque).powf(1.0 / f32::from(DIM_LAYERS))
        }
    })
}

/// A piece of a dim, its first column and row, and the columns and rows
/// it covers.
type Patch = (Piece, (u16, u16), (u16, u16));

/// Where each piece of `dim` goes. A window too small for a band along every
/// side takes the middle's shade all over.
fn dim_pieces(dim: &Dim, cell: (u16, u16)) -> Vec<Patch> {
    let ((x, y), (w, h)) = (dim.at, dim.size);
    let (bc, br) = (dim_band_cols(cell), DIM_BAND);
    if w < 2 * bc || h < 2 * br {
        return vec![(Piece::Middle, (x, y), (w, h))];
    }
    let (mc, mr) = (w - 2 * bc, h - 2 * br);
    let (right, bottom) = (x + bc + mc, y + br + mr);
    let corner = |right: bool, bottom: bool| Piece::Corner { right, bottom };
    let pieces = [
        (corner(false, false), (x, y), (bc, br)),
        (corner(true, false), (right, y), (bc, br)),
        (corner(false, true), (x, bottom), (bc, br)),
        (corner(true, true), (right, bottom), (bc, br)),
        (Piece::Level { bottom: false }, (x + bc, y), (mc, br)),
        (Piece::Level { bottom: true }, (x + bc, bottom), (mc, br)),
        (Piece::Upright { right: false }, (x, y + br), (bc, mr)),
        (Piece::Upright { right: true }, (right, y + br), (bc, mr)),
        (Piece::Middle, (x + bc, y + br), (mc, mr)),
    ];
    // A window only as large as its bands has no middle.
    pieces
        .into_iter()
        .filter(|&(_, _, (cols, rows))| cols > 0 && rows > 0)
        .collect()
}

/// Sends an image under `id` without showing it.
fn transmit(out: &mut String, id: u32, (color, look): (Rgb, Look), cell: (u16, u16)) {
    use base64::Engine as _;
    let (width, height) = size(look, cell);
    let rgba = match look {
        Look::Comet(lead) => comet_rgba(color, lead, cell),
        Look::Jolt(shape) => jolt_rgba(color, shape, cell),
        Look::Tide(wave) => tide_rgba(color, wave, cell),
        Look::Star { large } => star_rgba(color, large),
        Look::Sheen => sheen_rgba(color, cell),
        Look::Wash(wave) => wash_rgba(color, wave, cell),
        Look::Glow => glow_rgba(color, cell),
        Look::Dim { piece, whole } => dim_rgba(color, piece, whole, cell),
    };
    let data = base64::engine::general_purpose::STANDARD.encode(rgba);
    // Payloads go in chunks of at most 4096 bytes.
    let chunks: Vec<&[u8]> = data.as_bytes().chunks(4096).collect();
    for (i, chunk) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        let chunk = std::str::from_utf8(chunk).unwrap_or_default();
        if i == 0 {
            let _ = write!(
                out,
                "\x1b_Ga=t,f=32,s={width},v={height},i={id},q=2,m={more};{chunk}\x1b\\"
            );
        } else {
            let _ = write!(out, "\x1b_Gm={more};{chunk}\x1b\\");
        }
    }
}

fn delete_image(out: &mut String, id: u32) {
    let _ = write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\");
}

/// The windows onto `image` that show `comet` over each of its runs, with
/// ids counting on from `next`.
fn placements(comet: &Comet, image: u32, next: &mut u32, cell: (u16, u16)) -> Vec<Placement> {
    let cw = i32::from(cell.0);
    let (width, _) = size(Look::Comet(comet.lead), cell);
    let len = usize::from(comet.bar.end.saturating_sub(comet.bar.start));
    // The head sits at the band's center, measured from cell centers.
    let head = (f32::from(comet.bar.start) + anim::band_center(len, comet.phase) + 0.5)
        * f32::from(cell.0);
    let left = (head - behind(comet.lead, cell.0)).round() as i32;
    let right = left + i32::from(width);
    let mut out = Vec::new();
    for run in &comet.runs {
        let id = *next;
        *next += 1;
        let from = left.max(i32::from(run.start) * cw);
        let to = right.min(i32::from(run.end) * cw);
        if to <= from {
            continue;
        }
        out.push(Placement {
            image,
            id,
            row: comet.row,
            col: (from / cw) as u16,
            crop: (from - left) as u16,
            width: (to - from) as u16,
            height: cell.1,
            inset: (from % cw) as u16,
            drop: 0,
            layer: Layer::OverText,
            stretch: None,
        });
    }
    out
}

/// The tiles that cover `jolt`'s runs: each one's shape, first column, and
/// width in cells. A tile takes a new shape every step, and never its
/// neighbor's.
fn jolt_tiles(jolt: &Jolt) -> Vec<(u8, u16, u16)> {
    let mut out = Vec::new();
    for run in &jolt.runs {
        for (i, col) in (run.start..run.end).step_by(usize::from(TILE)).enumerate() {
            let shape = (i as u64 * 5 + u64::from(jolt.row) + jolt.step * 3) % u64::from(SHAPES);
            out.push((shape as u8, col, TILE.min(run.end - col)));
        }
    }
    out
}

/// The windows onto `image`, one wave of `tide`, that cover its runs end
/// to end with the wave where the clock has carried it.
fn tide_placements(
    tide: &Tide,
    wave: u8,
    image: u32,
    next: &mut u32,
    cell: (u16, u16),
) -> Vec<Placement> {
    let cw = i32::from(cell.0);
    let (cells, period) = WAVES[usize::from(wave)];
    let width = i32::from(cells) * cw;
    let travelled = ((tide.at % period) as f32 / period as f32 * width as f32) as i32;
    let shift = if wave == 0 { travelled } else { -travelled };
    let origin = i32::from(tide.start) * cw + shift;
    let mut out = Vec::new();
    for run in &tide.runs {
        let (mut from, to) = (i32::from(run.start) * cw, i32::from(run.end) * cw);
        while from < to {
            let crop = (from - origin).rem_euclid(width);
            let shown = (width - crop).min(to - from);
            out.push(Placement {
                image,
                id: *next,
                row: tide.row,
                col: (from / cw) as u16,
                crop: crop as u16,
                width: shown as u16,
                height: cell.1,
                inset: (from % cw) as u16,
                drop: 0,
                layer: Layer::OverText,
                stretch: None,
            });
            *next += 1;
            from += shown;
        }
    }
    out
}

/// The windows that show `stretches` over `runs`, with ids counting on
/// from `next`.
fn clipped(
    stretches: &[Stretch],
    runs: &[Range<u16>],
    row: u16,
    layer: Layer,
    next: &mut u32,
    cell: (u16, u16),
) -> Vec<Placement> {
    let cw = i32::from(cell.0);
    let mut out = Vec::new();
    for stretch in stretches {
        for run in runs {
            let id = *next;
            *next += 1;
            let from = stretch.from.max(i32::from(run.start) * cw);
            let to = stretch.to.min(i32::from(run.end) * cw);
            if to <= from {
                continue;
            }
            out.push(Placement {
                image: stretch.image,
                id,
                row,
                col: (from / cw) as u16,
                crop: (stretch.crop + from - stretch.from) as u16,
                width: (to - from) as u16,
                height: cell.1,
                inset: (from % cw) as u16,
                drop: 0,
                layer,
                stretch: None,
            });
        }
    }
    out
}

/// The stretch of the sheen's veil that puts its glint where the center
/// of the entry's shimmer band would be.
fn sheen_stretch(sheen: &Sheen, image: u32, cw: u16) -> Stretch {
    let cw = i32::from(cw);
    let cells = sheen.span.end.saturating_sub(sheen.span.start).min(ENTRY);
    let (from, len) = (i32::from(sheen.span.start) * cw, i32::from(cells) * cw);
    let spot = (anim::band_center(usize::from(cells), sheen.phase) + 0.5) * cw as f32;
    let crop = i32::from(SHEEN_REACH) * cw - spot.round() as i32;
    Stretch {
        image,
        from,
        to: from + len,
        crop: crop.clamp(0, 2 * i32::from(SHEEN_REACH) * cw - len),
    }
}

/// The stretches of one wave's veil, `image`, that cover the wash's span
/// with the wave where the clock has carried it.
fn wash_stretches(wash: &Wash, wave: u8, image: u32, cw: u16) -> Vec<Stretch> {
    let cw = i32::from(cw);
    let (cells, period) = WASHES[usize::from(wave)];
    let width = i32::from(cells) * cw;
    let travelled = ((wash.at % period) as f32 / period as f32 * width as f32) as i32;
    let shift = if wave == 0 { travelled } else { -travelled };
    let (mut from, to) = (
        i32::from(wash.span.start) * cw,
        i32::from(wash.span.end) * cw,
    );
    let origin = from + shift;
    let mut out = Vec::new();
    while from < to {
        let crop = (from - origin).rem_euclid(width);
        let shown = (width - crop).min(to - from);
        out.push(Stretch {
            image,
            from,
            to: from + shown,
            crop,
        });
        from += shown;
    }
    out
}

/// The two stretches of a glow's layer that cover its span: the image's
/// left end over the first half and its right end over the second, so
/// both ends of the entry fade out.
fn glow_stretches(glow: &Glow, image: u32, cw: u16) -> [Stretch; 2] {
    let cw = i32::from(cw);
    let (from, to) = (
        i32::from(glow.span.start) * cw,
        i32::from(glow.span.end) * cw,
    );
    let to = to.min(from + i32::from(ENTRY) * cw);
    let mid = from + (to - from) / 2;
    [
        Stretch {
            image,
            from,
            to: mid,
            crop: 0,
        },
        Stretch {
            image,
            from: mid,
            to,
            crop: i32::from(GLOW_CELLS) * cw - (to - mid),
        },
    ]
}

/// Sets each entry's look to where the animation clock has it at
/// `elapsed`; the rules' looks keep the time their frame was drawn at.
pub fn retime(graphics: &mut [Graphic], elapsed: Duration) {
    let phase = anim::phase(elapsed);
    for graphic in graphics {
        match graphic {
            Graphic::Sheen(sheen) => sheen.phase = phase,
            Graphic::Wash(wash) => wash.at = elapsed.as_millis() as u64,
            Graphic::Glow(glow) => {
                // The breath of `anim::breathe`.
                let breath = 0.5 * (1.0 - (std::f32::consts::TAU * phase).cos());
                glow.level = (breath * f32::from(GLOW_LAYERS)).round() as u8;
            }
            Graphic::Comet(_)
            | Graphic::Jolt(_)
            | Graphic::Tide(_)
            | Graphic::Twinkle(_)
            | Graphic::Dim(_) => {}
        }
    }
}

/// A number scattered from `n`, the same every time.
fn scatter(n: u32) -> u32 {
    let mut x = n.wrapping_mul(0x9e37_79b9) | 1;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    x >> 8
}

/// The stars of `twinkle` that are lit: whether each is large, its
/// column, and how far its image sits in from that cell's left and top.
/// Each star keeps its place, above or below the rule's middle, and
/// takes its turn a few steps after its neighbor.
fn stars(twinkle: &Twinkle, (cw, ch): (u16, u16)) -> Vec<(bool, u16, u16, u16)> {
    let mut out = Vec::new();
    let places = twinkle.bar.clone().step_by(usize::from(STAR_GAP));
    for (i, first) in places.enumerate() {
        let turn = (twinkle.step + i as u64 * 3) % STAR_TURNS;
        if turn >= 2 {
            continue;
        }
        let seed = scatter(i as u32 * 4 + u32::from(twinkle.row) * 4096);
        let col = first + (seed % u32::from(STAR_GAP)) as u16;
        if !twinkle.runs.iter().any(|run| run.contains(&col)) {
            continue;
        }
        let large = turn == 1;
        let side = star_side(large);
        if side > cw || side > ch {
            continue;
        }
        // The star's center keeps clear of the rule and the cell's edges.
        let mid = i32::from(ch) / 2;
        let reach = (mid - 7).max(1) as u32;
        let away = 4 + (scatter(seed + 1) % reach) as i32;
        let center = if scatter(seed + 2).is_multiple_of(2) {
            mid - away
        } else {
            mid + away
        };
        let drop = (center - i32::from(side) / 2).clamp(0, i32::from(ch - side));
        let x = 2 + scatter(seed + 3) % u32::from(cw.saturating_sub(4).max(1));
        let inset = (x as i32 - i32::from(side) / 2).clamp(0, i32::from(cw - side));
        out.push((large, col, inset as u16, drop as u16));
    }
    out
}

/// The image id holding `look`, a color and what it shows, sent first if
/// the terminal lacks it. `None` when every id holds a look in use.
fn image_for(
    drawn: &mut Drawn,
    out: &mut String,
    look: (Rgb, Look),
    used: &[(Rgb, Look)],
) -> Option<u32> {
    let id = |slot: usize| FIRST_ID + slot as u32;
    if let Some(slot) = drawn.images.iter().position(|&c| c == Some(look)) {
        return Some(id(slot));
    }
    // A look not on screen may be back soon, so it goes only when no id
    // is free.
    let slot = drawn.images.iter().position(Option::is_none).or_else(|| {
        drawn
            .images
            .iter()
            .position(|c| c.is_some_and(|c| !used.contains(&c)))
    })?;
    if drawn.images[slot].is_some() {
        delete_image(out, id(slot));
        drawn.placed.retain(|p| p.image != id(slot));
    }
    transmit(out, id(slot), look, drawn.cell);
    drawn.images[slot] = Some(look);
    Some(id(slot))
}

/// The color and look of every image `graphic` is drawn with.
fn looks(graphic: &Graphic) -> Vec<(Rgb, Look)> {
    match graphic {
        Graphic::Comet(comet) => vec![(comet.color, Look::Comet(comet.lead))],
        Graphic::Jolt(jolt) => jolt_tiles(jolt)
            .iter()
            .map(|&(shape, ..)| (jolt.color, Look::Jolt(shape)))
            .collect(),
        Graphic::Tide(tide) => vec![(tide.color, Look::Tide(0)), (tide.color, Look::Tide(1))],
        Graphic::Twinkle(_) => vec![star_look(false), star_look(true)],
        Graphic::Sheen(sheen) => vec![(sheen.bg, Look::Sheen)],
        Graphic::Wash(wash) => vec![(wash.bg, Look::Wash(0)), (wash.bg, Look::Wash(1))],
        Graphic::Glow(glow) => vec![(glow.color, Look::Glow)],
        Graphic::Dim(dim) => {
            let whole = dim.level >= DIM_LAYERS;
            let pieces = [false, true].into_iter().flat_map(|a| {
                [false, true].into_iter().map(move |b| Piece::Corner {
                    right: a,
                    bottom: b,
                })
            });
            pieces
                .chain([
                    Piece::Level { bottom: false },
                    Piece::Level { bottom: true },
                    Piece::Upright { right: false },
                    Piece::Upright { right: true },
                    Piece::Middle,
                ])
                .map(|piece| (dim.color, Look::Dim { piece, whole }))
                .collect()
        }
    }
}

fn star_look(large: bool) -> (Rgb, Look) {
    let color = if large { pet::WHITE } else { pet::YELLOW };
    (color, Look::Star { large })
}

/// What to write so the terminal shows `graphics` and nothing else of
/// what `drawn` says it holds; empty when it already does.
pub fn update(drawn: &mut Drawn, graphics: &[Graphic], cell: (u16, u16)) -> String {
    let mut out = String::new();
    if !drawn.cleared || drawn.cell != cell {
        // Images are drawn for one cell size, and a server that was
        // replaced may have left its own behind.
        for slot in 0..IMAGES {
            delete_image(&mut out, FIRST_ID + slot as u32);
        }
        *drawn = Drawn {
            cleared: true,
            cell,
            ..Drawn::default()
        };
    }
    let used: Vec<(Rgb, Look)> = graphics.iter().flat_map(looks).collect();
    let mut placed = Vec::new();
    let mut next = 1;
    for graphic in graphics {
        match graphic {
            Graphic::Comet(comet) => {
                let look = (comet.color, Look::Comet(comet.lead));
                if let Some(image) = image_for(drawn, &mut out, look, &used) {
                    placed.extend(placements(comet, image, &mut next, cell));
                }
            }
            Graphic::Jolt(jolt) => {
                for (shape, col, cols) in jolt_tiles(jolt) {
                    let id = next;
                    next += 1;
                    let look = (jolt.color, Look::Jolt(shape));
                    if let Some(image) = image_for(drawn, &mut out, look, &used) {
                        placed.push(Placement {
                            image,
                            id,
                            row: jolt.row,
                            col,
                            crop: 0,
                            width: cols * cell.0,
                            height: cell.1,
                            inset: 0,
                            drop: 0,
                            layer: Layer::OverText,
                            stretch: None,
                        });
                    }
                }
            }
            Graphic::Tide(tide) => {
                for wave in 0..WAVES.len() as u8 {
                    let look = (tide.color, Look::Tide(wave));
                    if let Some(image) = image_for(drawn, &mut out, look, &used) {
                        placed.extend(tide_placements(tide, wave, image, &mut next, cell));
                    }
                }
            }
            Graphic::Twinkle(twinkle) => {
                for (large, col, inset, drop) in stars(twinkle, cell) {
                    let id = next;
                    next += 1;
                    if let Some(image) = image_for(drawn, &mut out, star_look(large), &used) {
                        placed.push(Placement {
                            image,
                            id,
                            row: twinkle.row,
                            col,
                            crop: 0,
                            width: star_side(large),
                            height: star_side(large),
                            inset,
                            drop,
                            layer: Layer::OverText,
                            stretch: None,
                        });
                    }
                }
            }
            Graphic::Sheen(sheen) => {
                if let Some(image) = image_for(drawn, &mut out, (sheen.bg, Look::Sheen), &used) {
                    let stretch = [sheen_stretch(sheen, image, cell.0)];
                    placed.extend(clipped(
                        &stretch,
                        &sheen.runs,
                        sheen.row,
                        Layer::OverText,
                        &mut next,
                        cell,
                    ));
                }
            }
            Graphic::Wash(wash) => {
                for wave in 0..WASHES.len() as u8 {
                    let look = (wash.bg, Look::Wash(wave));
                    if let Some(image) = image_for(drawn, &mut out, look, &used) {
                        let stretches = wash_stretches(wash, wave, image, cell.0);
                        placed.extend(clipped(
                            &stretches,
                            &wash.runs,
                            wash.row,
                            Layer::OverText,
                            &mut next,
                            cell,
                        ));
                    }
                }
            }
            Graphic::Glow(glow) => {
                if let Some(image) = image_for(drawn, &mut out, (glow.color, Look::Glow), &used) {
                    let stretches = glow_stretches(glow, image, cell.0);
                    for _ in 0..glow.level.min(GLOW_LAYERS) {
                        placed.extend(clipped(
                            &stretches,
                            &glow.runs,
                            glow.row,
                            Layer::UnderText,
                            &mut next,
                            cell,
                        ));
                    }
                }
            }
            Graphic::Dim(dim) => {
                // Faded all the way in, one whole image does for the
                // layers.
                let whole = dim.level >= DIM_LAYERS;
                let layers = if whole { 1 } else { dim.level };
                let pieces: Vec<(Patch, Option<u32>)> = dim_pieces(dim, cell)
                    .into_iter()
                    .map(|patch| {
                        let look = Look::Dim {
                            piece: patch.0,
                            whole,
                        };
                        (patch, image_for(drawn, &mut out, (dim.color, look), &used))
                    })
                    .collect();
                // A layer's pieces keep their ids as more are laid over.
                for _ in 0..layers {
                    for &((piece, (col, row), (cols, rows)), image) in &pieces {
                        let id = next;
                        next += 1;
                        let (width, height) = size(Look::Dim { piece, whole }, cell);
                        if let Some(image) = image {
                            placed.push(Placement {
                                image,
                                id,
                                row,
                                col,
                                crop: 0,
                                width,
                                height,
                                inset: 0,
                                drop: 0,
                                layer: Layer::OverWindow,
                                stretch: Some((cols, rows)),
                            });
                        }
                    }
                }
            }
        }
    }
    for old in &drawn.placed {
        if !placed
            .iter()
            .any(|p| (p.image, p.id) == (old.image, old.id))
        {
            let _ = write!(out, "\x1b_Ga=d,d=i,i={},p={},q=2\x1b\\", old.image, old.id);
        }
    }
    for p in &placed {
        if drawn.placed.contains(p) {
            continue;
        }
        // Placing again under the same ids moves the window already there.
        let z = match p.layer {
            Layer::UnderText => -1,
            Layer::OverText => 1,
            Layer::OverWindow => 2,
        };
        let stretch = p
            .stretch
            .map_or(String::new(), |(cols, rows)| format!("c={cols},r={rows},"));
        let _ = write!(
            out,
            "\x1b[{};{}H\x1b_Ga=p,i={},p={},x={},y=0,w={},h={},X={},Y={},{stretch}z={z},C=1,q=2\x1b\\",
            p.row + 1,
            p.col + 1,
            p.image,
            p.id,
            p.crop,
            p.width,
            p.height,
            p.inset,
            p.drop,
        );
    }
    drawn.placed = placed;
    if out.is_empty() {
        return out;
    }
    // Saving and restoring the cursor keeps the placements from moving it.
    format!("\x1b[?2026h\x1b7{out}\x1b8\x1b[?2026l")
}

/// Forgets what the terminal holds, so the next update starts over.
pub fn forget(drawn: &mut Drawn) {
    *drawn = Drawn::default();
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init)]
mod tests {
    use super::*;

    const CELL: (u16, u16) = (10, 20);

    fn comet(phase: f32, runs: Vec<Range<u16>>) -> Comet {
        Comet {
            row: 3,
            bar: 0..100,
            runs,
            phase,
            lead: STEPS,
            color: (200, 150, 50),
        }
    }

    /// The phase that puts the band's center on column `col` of a
    /// 100-column bar, whose band has 10 columns of padding either side.
    fn phase_at(col: f32) -> f32 {
        (col + 10.0) / 120.0
    }

    #[test]
    fn head_sits_at_the_band_center() {
        let c = comet(phase_at(50.0), vec![0..100]);
        let placed = placements(&c, 9, &mut 1, CELL);
        // The head is at the center of column 50, the tail 12 cells back.
        assert_eq!(
            placed,
            vec![Placement {
                image: 9,
                id: 1,
                row: 3,
                col: 38,
                crop: 0,
                width: 140,
                height: 20,
                inset: 5,
                drop: 0,
                layer: Layer::OverText,
                stretch: None,
            }]
        );
    }

    #[test]
    fn comet_is_cut_to_the_rule_runs() {
        let c = comet(phase_at(50.0), vec![0..2, 40..45, 51..100]);
        let placed = placements(&c, 9, &mut 1, CELL);
        // The image spans pixels 385..525: nothing reaches the first run.
        assert_eq!(placed.len(), 2);
        assert_eq!(
            (placed[0].id, placed[0].col, placed[0].crop, placed[0].width),
            (2, 40, 15, 50)
        );
        assert_eq!(placed[0].inset, 0);
        assert_eq!(
            (placed[1].id, placed[1].col, placed[1].crop, placed[1].width),
            (3, 51, 125, 15)
        );
    }

    #[test]
    fn update_sends_the_image_once_and_then_only_moves_it() {
        let mut drawn = Drawn::default();
        let first = update(
            &mut drawn,
            &[Graphic::Comet(comet(phase_at(50.0), vec![0..100]))],
            CELL,
        );
        assert!(first.contains("a=t,f=32,s=140,v=20"));
        assert!(first.contains("\x1b[4;39H\x1b_Ga=p,"));
        let same = update(
            &mut drawn,
            &[Graphic::Comet(comet(phase_at(50.0), vec![0..100]))],
            CELL,
        );
        assert_eq!(same, "");
        let moved = update(
            &mut drawn,
            &[Graphic::Comet(comet(phase_at(51.0), vec![0..100]))],
            CELL,
        );
        assert!(!moved.contains("a=t"));
        assert!(moved.contains("\x1b[4;40H\x1b_Ga=p,"));
    }

    #[test]
    fn update_deletes_a_placement_that_is_gone() {
        let mut drawn = Drawn::default();
        update(
            &mut drawn,
            &[Graphic::Comet(comet(phase_at(50.0), vec![0..100]))],
            CELL,
        );
        let gone = update(&mut drawn, &[], CELL);
        assert!(gone.contains(&format!("a=d,d=i,i={FIRST_ID},p=1")));
        assert_eq!(update(&mut drawn, &[], CELL), "");
    }

    #[test]
    fn update_starts_over_when_the_cell_size_changes() {
        let mut drawn = Drawn::default();
        update(
            &mut drawn,
            &[Graphic::Comet(comet(phase_at(50.0), vec![0..100]))],
            CELL,
        );
        let resized = update(
            &mut drawn,
            &[Graphic::Comet(comet(phase_at(50.0), vec![0..100]))],
            (8, 16),
        );
        assert!(resized.contains(&format!("a=d,d=I,i={FIRST_ID}")));
        assert!(resized.contains("a=t,f=32,s=112,v=16"));
    }

    #[test]
    fn a_color_no_longer_shown_gives_up_its_image() {
        let mut drawn = Drawn::default();
        for i in 0..=IMAGES as u8 {
            let mut c = comet(phase_at(50.0), vec![0..100]);
            c.color = (i, 0, 0);
            let out = update(&mut drawn, &[Graphic::Comet(c)], CELL);
            assert!(out.contains("a=t"), "color {i} is sent");
        }
        assert_eq!(
            drawn.images[0],
            Some(((IMAGES as u8, 0, 0), Look::Comet(STEPS)))
        );
    }

    #[test]
    fn image_is_clear_at_the_tail_and_solid_at_the_head() {
        let px = comet_rgba((200, 150, 50), STEPS, CELL);
        let alpha = |x: usize, y: usize| px[(y * 140 + x) * 4 + 3];
        assert_eq!(alpha(0, 10), 0);
        assert_eq!(alpha(120, 10), 255);
        assert_eq!(alpha(120, 0), alpha(120, 19));
        assert!(alpha(120, 0) < 40, "the halo fades by the cell's edge");
    }

    #[test]
    fn head_sits_mid_tail_at_rest_and_leads_at_pace() {
        assert_eq!((lead(0.0), lead(0.5), lead(1.0), lead(3.0)), (0, 8, 16, 16));
        let px = comet_rgba((200, 150, 50), 0, CELL);
        let alpha = |x: usize| px[(10 * 140 + x) * 4 + 3];
        assert_eq!(alpha(70), 255, "the head is in the middle");
        assert_eq!(alpha(40), alpha(100), "with as much tail either side");
        let mut c = comet(phase_at(50.0), vec![0..100]);
        c.lead = 0;
        // The head is still at the center of column 50, the tail 7 cells
        // back.
        let placed = placements(&c, 9, &mut 1, CELL);
        assert_eq!((placed[0].col, placed[0].inset), (43, 5));
    }

    #[test]
    fn each_place_of_the_head_is_its_own_image() {
        let mut drawn = Drawn::default();
        let mut c = comet(phase_at(50.0), vec![0..100]);
        update(&mut drawn, &[Graphic::Comet(c.clone())], CELL);
        c.lead = 3;
        let out = update(&mut drawn, &[Graphic::Comet(c.clone())], CELL);
        assert!(out.contains(&format!("a=t,f=32,s=140,v=20,i={}", FIRST_ID + 1)));
        assert!(out.contains(&format!("a=d,d=i,i={FIRST_ID},p=1")));
        c.lead = STEPS;
        let back = update(&mut drawn, &[Graphic::Comet(c.clone())], CELL);
        assert!(!back.contains("a=t"), "an image already sent is kept");
    }

    fn jolt(step: u64, runs: Vec<Range<u16>>) -> Jolt {
        Jolt {
            row: 3,
            runs,
            step,
            color: (200, 0, 0),
        }
    }

    #[test]
    fn jolt_tile_is_one_color_and_meets_the_rule_at_both_ends() {
        for shape in 0..SHAPES {
            let px = jolt_rgba((200, 0, 0), shape, CELL);
            let at = |x: usize, y: usize| &px[(y * 160 + x) * 4..][..4];
            assert_eq!(
                at(0, 10),
                [200, 0, 0, 255],
                "shape {shape} starts on the rule"
            );
            assert!(
                at(159, 9)[3] == 255 || at(159, 10)[3] == 255,
                "shape {shape} ends on it"
            );
            assert!(px.chunks(4).all(|p| p == [0; 4] || p == [200, 0, 0, 255]));
            // Every column carries the line, and somewhere it leaves the
            // rule's own two rows of pixels.
            for x in 0..160 {
                assert!((0..20).any(|y| at(x, y)[3] == 255), "column {x}");
            }
            assert!((0..160).any(|x| at(x, 4)[3] == 255 || at(x, 15)[3] == 255));
        }
        assert_ne!(
            jolt_rgba((200, 0, 0), 0, CELL),
            jolt_rgba((200, 0, 0), 1, CELL)
        );
    }

    #[test]
    fn jolt_tiles_cover_the_runs_and_change_every_step() {
        let tiles = jolt_tiles(&jolt(0, vec![0..2, 10..50]));
        let spans: Vec<(u16, u16)> = tiles.iter().map(|&(_, col, cols)| (col, cols)).collect();
        assert_eq!(spans, vec![(0, 2), (10, 16), (26, 16), (42, 8)]);
        assert_ne!(tiles[1].0, tiles[2].0, "neighbors differ");
        let next = jolt_tiles(&jolt(1, vec![0..2, 10..50]));
        for (a, b) in tiles.iter().zip(&next) {
            assert_ne!(a.0, b.0, "a tile takes a new shape each step");
        }
    }

    #[test]
    fn update_places_a_jolt_and_deletes_it_when_it_ends() {
        let mut drawn = Drawn::default();
        let out = update(&mut drawn, &[Graphic::Jolt(jolt(0, vec![10..20]))], CELL);
        assert!(out.contains("a=t,f=32,s=160,v=20"));
        assert!(out.contains("\x1b[4;11H\x1b_Ga=p,"));
        assert!(out.contains("x=0,y=0,w=100,h=20,X=0,Y=0"));
        let same = update(&mut drawn, &[Graphic::Jolt(jolt(0, vec![10..20]))], CELL);
        assert_eq!(same, "");
        let gone = update(&mut drawn, &[], CELL);
        assert!(gone.contains(&format!("a=d,d=i,i={FIRST_ID},p=1")));
    }

    fn tide(at: u64, runs: Vec<Range<u16>>) -> Tide {
        Tide {
            row: 3,
            start: 0,
            runs,
            at,
            color: (0, 100, 200),
        }
    }

    #[test]
    fn tide_halves_swell_either_side_of_the_middle() {
        let alpha = |wave: u8, x: usize, y: usize| {
            let px = tide_rgba((0, 100, 200), wave, CELL);
            let width = usize::from(WAVES[usize::from(wave)].0) * 10;
            px[(y * width + x) * 4 + 3]
        };
        // The first wave crests a quarter of the way along, above the
        // middle, and is thinnest and faintest at three quarters.
        assert!(alpha(0, 85, 9) > 250);
        assert!(alpha(0, 85, 8) > 0, "the crest is over a pixel thick");
        assert_eq!(alpha(0, 85, 10), 0, "and stays above the middle");
        assert_eq!(alpha(0, 255, 8), 0);
        assert!((1..110).contains(&alpha(0, 255, 9)));
        assert!(alpha(1, 52, 10) > 250, "the second lies below");
        assert_eq!(alpha(1, 52, 9), 0);
    }

    #[test]
    fn tide_covers_its_runs_and_travels_both_ways() {
        let t = tide(0, vec![0..2, 10..50]);
        let a = tide_placements(&t, 0, 9, &mut 1, CELL);
        let spans: Vec<(u16, u16, u16)> = a.iter().map(|p| (p.col, p.crop, p.width)).collect();
        // The wave is 340 pixels long and starts at the bar's first column.
        assert_eq!(spans, vec![(0, 0, 20), (10, 100, 240), (34, 0, 160)]);
        // A tenth of the first wave's period carries it 34 pixels right.
        let later = tide(700, vec![10..50]);
        let a = tide_placements(&later, 0, 9, &mut 1, CELL);
        assert_eq!((a[0].crop, a[0].width), (66, 274));
        assert_eq!((a[1].col, a[1].inset, a[1].crop), (37, 4, 0));
        // And a tenth of the second's carries it 21 pixels left.
        let later = tide(1000, vec![10..50]);
        let b = tide_placements(&later, 1, 9, &mut 1, CELL);
        assert_eq!((b[0].crop, b[0].width), (121, 89));
    }

    #[test]
    fn update_sends_a_tide_once_and_then_only_slides_it() {
        let mut drawn = Drawn::default();
        let first = update(&mut drawn, &[Graphic::Tide(tide(0, vec![0..40]))], CELL);
        assert!(first.contains("a=t,f=32,s=340,v=20"));
        assert!(first.contains("a=t,f=32,s=210,v=20"));
        let later = update(&mut drawn, &[Graphic::Tide(tide(700, vec![0..40]))], CELL);
        assert!(!later.contains("a=t"));
        assert!(later.contains("a=p,"));
        let gone = update(&mut drawn, &[], CELL);
        assert!(gone.contains("a=d,d=i"));
    }

    fn twinkle(step: u64, runs: Vec<Range<u16>>) -> Twinkle {
        Twinkle {
            row: 3,
            bar: 0..80,
            runs,
            step,
        }
    }

    #[test]
    fn stars_take_turns_small_then_large_and_keep_their_places() {
        let lit = |step: u64| stars(&twinkle(step, vec![0..80]), CELL);
        // Ten places, three steps apart on a cycle of eight.
        let (small, large) = (lit(0), lit(1));
        assert!(!small.is_empty() && small.len() < 5, "{small:?}");
        let first = small.iter().find(|s| !s.0).expect("a star newly lit");
        assert!(
            large.iter().any(|s| s.0 && s.1 == first.1),
            "it grows where it stands"
        );
        assert_eq!(lit(8), small, "and the cycle comes round");
        for step in 0..8 {
            for (big, col, inset, drop) in lit(step) {
                let side = star_side(big);
                assert!(col < 80 && inset + side <= 10 && drop + side <= 20);
                // Clear of the rule's own two rows of pixels.
                assert!(drop + side <= 9 || drop >= 11, "drop {drop}");
            }
        }
    }

    #[test]
    fn stars_stay_within_the_rule_runs() {
        for step in 0..8 {
            for (_, col, ..) in stars(&twinkle(step, vec![20..30]), CELL) {
                assert!((20..30).contains(&col));
            }
        }
        let all: usize = (0..8)
            .map(|s| stars(&twinkle(s, vec![0..80]), CELL).len())
            .sum();
        assert_eq!(all, 20, "each of ten stars shows twice a cycle");
    }

    #[test]
    fn update_places_stars_and_deletes_them_when_they_go_out() {
        let mut drawn = Drawn::default();
        let out = update(
            &mut drawn,
            &[Graphic::Twinkle(twinkle(0, vec![0..80]))],
            CELL,
        );
        assert!(out.contains("a=t,f=32,s=3,v=3"));
        assert!(out.contains("w=3,h=3,"));
        let dark = update(&mut drawn, &[], CELL);
        assert!(dark.contains("a=d,d=i"));
    }

    const BG: Rgb = (30, 30, 46);

    fn sheen(phase: f32, runs: Vec<Range<u16>>) -> Sheen {
        Sheen {
            row: 3,
            span: 2..22,
            runs,
            phase,
            bg: BG,
        }
    }

    #[test]
    fn sheen_veil_is_half_opaque_and_clear_along_a_slanted_line() {
        let px = sheen_rgba(BG, CELL);
        let alpha = |x: usize, y: usize| px[(y * 780 + x) * 4 + 3];
        assert_eq!(&px[..3], [30, 30, 46]);
        assert_eq!(alpha(0, 10), 128, "far from the glint the veil is half");
        assert!(alpha(390, 10) < 3, "and clear at its middle");
        // The line leans forward at the top: clear further right there.
        assert!(alpha(395, 0) < alpha(385, 0));
        assert!(alpha(385, 19) < alpha(395, 19));
        assert!(alpha(420, 10) > 40 && alpha(420, 10) < 128, "the skirt");
    }

    #[test]
    fn sheen_glint_sits_at_the_band_center() {
        // A 20-cell entry's band runs from 10 cells before it to 10 after.
        let stretch = sheen_stretch(&sheen(0.5, vec![2..22]), 9, 10);
        assert_eq!((stretch.from, stretch.to), (20, 220));
        // Mid-sweep the glint, at pixel 390 of the veil, is 105 pixels in.
        assert_eq!(stretch.crop, 285);
        let start = sheen_stretch(&sheen(0.0, vec![2..22]), 9, 10);
        assert_eq!(start.crop, 485, "before the entry as the sweep begins");
    }

    #[test]
    fn update_sends_a_sheen_once_and_cuts_it_to_the_runs() {
        let mut drawn = Drawn::default();
        let first = update(
            &mut drawn,
            &[Graphic::Sheen(sheen(0.5, vec![2..5, 9..22]))],
            CELL,
        );
        assert!(first.contains("a=t,f=32,s=780,v=20"));
        assert!(first.contains("\x1b[4;3H\x1b_Ga=p,"));
        assert!(first.contains("x=285,y=0,w=30,h=20,X=0,Y=0,z=1"));
        assert!(first.contains("x=355,y=0,w=130,h=20,X=0,Y=0,z=1"));
        let moved = update(
            &mut drawn,
            &[Graphic::Sheen(sheen(0.51, vec![2..5, 9..22]))],
            CELL,
        );
        assert!(!moved.contains("a=t"));
        assert!(moved.contains("x=281,"));
    }

    #[test]
    fn wash_veils_leave_between_half_and_all_of_the_color() {
        let through = |wave: u8, x: usize| {
            let px = wash_rgba(BG, wave, CELL);
            1.0 - f32::from(px[x * 4 + 3]) / 255.0
        };
        // Each wave crests a quarter of the way along its length.
        assert!((through(0, 40) - 1.0).abs() < 0.01);
        assert!((through(1, 25) - 1.0).abs() < 0.01);
        let dimmest = through(0, 120) * through(1, 75);
        assert!((dimmest - 0.5).abs() < 0.02, "{dimmest}");
    }

    #[test]
    fn wash_covers_the_entry_and_travels() {
        let wash = |at: u64| Wash {
            row: 3,
            span: 2..22,
            runs: vec![2..22],
            at,
            bg: BG,
        };
        let spans = |at: u64, wave: u8| -> Vec<(i32, i32, i32)> {
            wash_stretches(&wash(at), wave, 9, 10)
                .iter()
                .map(|s| (s.from, s.to, s.crop))
                .collect()
        };
        assert_eq!(spans(0, 0), vec![(20, 180, 0), (180, 220, 0)]);
        // A tenth of the first wave's period carries it 16 pixels right.
        assert_eq!(
            spans(700, 0),
            vec![(20, 36, 144), (36, 196, 0), (196, 220, 0)]
        );
        // And of the second's, 10 pixels left.
        assert_eq!(spans(1000, 1)[0], (20, 110, 10));
    }

    fn glow(level: u8, runs: Vec<Range<u16>>) -> Glow {
        Glow {
            row: 3,
            span: 2..22,
            runs,
            level,
            color: (200, 0, 0),
        }
    }

    #[test]
    fn glow_fades_at_its_edges_and_ends() {
        let px = glow_rgba((200, 0, 0), CELL);
        let alpha = |x: usize, y: usize| px[(y * 320 + x) * 4 + 3];
        assert_eq!(alpha(160, 10), 13);
        assert!(alpha(160, 0) < alpha(160, 10));
        assert!(alpha(0, 10) < 2 && alpha(319, 10) < 2);
        let [left, right] = glow_stretches(&glow(1, vec![2..22]), 9, 10);
        assert_eq!((left.from, left.to, left.crop), (20, 120, 0));
        assert_eq!((right.from, right.to, right.crop), (120, 220, 220));
    }

    #[test]
    fn glow_is_as_strong_as_its_layers_and_lies_under_the_text() {
        let mut drawn = Drawn::default();
        let out = update(&mut drawn, &[Graphic::Glow(glow(3, vec![2..22]))], CELL);
        assert_eq!(out.matches("a=t,").count(), 1);
        assert_eq!(out.matches("a=p,").count(), 6);
        assert!(out.contains("z=-1,"));
        let fewer = update(&mut drawn, &[Graphic::Glow(glow(2, vec![2..22]))], CELL);
        assert_eq!(fewer.matches("a=d,d=i").count(), 2);
        assert!(!fewer.contains("a=p,"));
        let none = update(&mut drawn, &[Graphic::Glow(glow(0, vec![2..22]))], CELL);
        assert_eq!(none.matches("a=d,d=i").count(), 4);
    }

    #[test]
    fn retime_moves_the_entries_with_the_clock() {
        let mut all = vec![
            Graphic::Sheen(sheen(0.0, vec![2..22])),
            Graphic::Glow(glow(0, vec![2..22])),
        ];
        // Half way through the two seconds of a sweep or a breath.
        retime(&mut all, Duration::from_secs(1));
        let Graphic::Sheen(sheen) = &all[0] else {
            panic!("a sheen");
        };
        assert_eq!(sheen.phase, 0.5);
        let Graphic::Glow(glow) = &all[1] else {
            panic!("a glow");
        };
        assert_eq!(glow.level, GLOW_LAYERS, "the breath is at its fullest");
    }

    fn dim(level: u8, size: (u16, u16)) -> Dim {
        Dim {
            at: (10, 5),
            size,
            level,
            color: (20, 20, 30),
        }
    }

    #[test]
    fn dim_deepens_from_the_middle_to_the_edge() {
        let alpha = |piece: Piece, x: usize, y: usize| {
            let px = dim_rgba((20, 20, 30), piece, true, CELL);
            let (width, _) = size(Look::Dim { piece, whole: true }, CELL);
            px[(y * usize::from(width) + x) * 4 + 3]
        };
        // 70% shows through the middle and 38% at the very edge.
        assert_eq!(alpha(Piece::Middle, 0, 0), 77);
        let top = Piece::Level { bottom: false };
        assert!(
            (155..=158).contains(&alpha(top, 0, 0)),
            "{}",
            alpha(top, 0, 0)
        );
        assert!(
            alpha(top, 0, 39) <= 78,
            "the band ends at the middle's shade"
        );
        assert_eq!(
            alpha(Piece::Level { bottom: true }, 0, 39),
            alpha(top, 0, 0)
        );
        let left = Piece::Upright { right: false };
        assert_eq!(alpha(left, 0, 0), alpha(top, 0, 0));
        // A corner is as deep as its nearer edge makes it.
        let corner = Piece::Corner {
            right: false,
            bottom: false,
        };
        assert_eq!(alpha(corner, 30, 5), alpha(top, 0, 5));
        assert_eq!(alpha(corner, 5, 30), alpha(left, 5, 0));
    }

    #[test]
    fn dim_layers_come_to_the_whole() {
        for piece in [Piece::Middle, Piece::Level { bottom: false }] {
            let first = |whole: bool| f32::from(dim_rgba((0, 0, 0), piece, whole, CELL)[3]) / 255.0;
            let through = (1.0 - first(false)).powi(i32::from(DIM_LAYERS));
            assert!((through - (1.0 - first(true))).abs() < 0.02, "{piece:?}");
        }
    }

    #[test]
    fn dim_pieces_tile_the_window() {
        // A 10x20 cell makes the side bands 4 columns to the 2 rows.
        let pieces = dim_pieces(&dim(DIM_LAYERS, (40, 12)), CELL);
        assert_eq!(pieces.len(), 9);
        let cells: u32 = pieces
            .iter()
            .map(|&(_, _, (w, h))| u32::from(w) * u32::from(h))
            .sum();
        assert_eq!(cells, 40 * 12);
        assert_eq!(
            pieces[3],
            (
                Piece::Corner {
                    right: true,
                    bottom: true
                },
                (46, 15),
                (4, 2),
            )
        );
        assert_eq!(pieces[8], (Piece::Middle, (14, 7), (32, 8)));
        // Too small for bands, a window is the middle's shade all over.
        let small = dim_pieces(&dim(DIM_LAYERS, (6, 12)), CELL);
        assert_eq!(small, vec![(Piece::Middle, (10, 5), (6, 12))]);
        // And one only as wide as its bands has no middle to it.
        assert_eq!(dim_pieces(&dim(DIM_LAYERS, (8, 12)), CELL).len(), 6);
    }

    #[test]
    fn update_stretches_a_dim_over_the_window_above_its_other_images() {
        let mut drawn = Drawn::default();
        let out = update(&mut drawn, &[Graphic::Dim(dim(DIM_LAYERS, (40, 12)))], CELL);
        assert_eq!(out.matches("a=t,").count(), 9);
        assert_eq!(out.matches("a=p,").count(), 9);
        // The middle is one pixel over 32 columns and 8 rows.
        assert!(out.contains("\x1b[8;15H\x1b_Ga=p,"));
        assert!(out.contains("x=0,y=0,w=1,h=1,X=0,Y=0,c=32,r=8,z=2,"));
        assert_eq!(
            update(&mut drawn, &[Graphic::Dim(dim(DIM_LAYERS, (40, 12)))], CELL),
            ""
        );
    }

    #[test]
    fn a_dim_fades_in_by_layers() {
        let mut drawn = Drawn::default();
        let one = update(&mut drawn, &[Graphic::Dim(dim(1, (40, 12)))], CELL);
        assert_eq!(one.matches("a=p,").count(), 9);
        let two = update(&mut drawn, &[Graphic::Dim(dim(2, (40, 12)))], CELL);
        assert!(!two.contains("a=t,"), "the layers are one set of images");
        assert_eq!(two.matches("a=p,").count(), 9);
        let whole = update(&mut drawn, &[Graphic::Dim(dim(DIM_LAYERS, (40, 12)))], CELL);
        assert_eq!(whole.matches("a=t,").count(), 9);
        assert_eq!(whole.matches("a=d,d=i").count(), 18);
        let none = update(&mut drawn, &[Graphic::Dim(dim(0, (40, 12)))], CELL);
        assert!(!none.contains("a=p,"));
    }
}
