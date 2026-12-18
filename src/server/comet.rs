//! Kitty graphics images drawn over a tab bar's rule. The comet runs
//! along a working tab's rule in place of the shimmer band, moved by
//! pixels, its head in the middle of its tail at rest and leading it at
//! full pace. The jolt bends a blocked tab's rule into a jagged line.

use std::fmt::Write as _;
use std::ops::Range;

use crate::server::anim;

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
/// The image ids these are transmitted under, one per color and look.
const FIRST_ID: u32 = 7_573_700;
const IMAGES: usize = 48;

/// What an image shows, besides its color.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Look {
    /// A comet with its head at this place along the tail, of `STEPS`.
    Comet(u8),
    /// A tile of jagged line in this shape, of `SHAPES`.
    Jolt(u8),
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
    /// Pixels in from the left edge of the cell at `col`.
    inset: u16,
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

/// Sends an image under `id` without showing it.
fn transmit(out: &mut String, id: u32, (color, look): (Rgb, Look), cell: (u16, u16)) {
    use base64::Engine as _;
    let (width, height) = size(look, cell);
    let rgba = match look {
        Look::Comet(lead) => comet_rgba(color, lead, cell),
        Look::Jolt(shape) => jolt_rgba(color, shape, cell),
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
            inset: (from % cw) as u16,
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

/// What to write so the terminal shows `comets` and `jolts` and nothing
/// else of what `drawn` says it holds; empty when it already does.
pub fn update(drawn: &mut Drawn, comets: &[Comet], jolts: &[Jolt], cell: (u16, u16)) -> String {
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
    let tiles: Vec<(&Jolt, Vec<(u8, u16, u16)>)> =
        jolts.iter().map(|jolt| (jolt, jolt_tiles(jolt))).collect();
    let used: Vec<(Rgb, Look)> = comets
        .iter()
        .map(|c| (c.color, Look::Comet(c.lead)))
        .chain(tiles.iter().flat_map(|(jolt, tiles)| {
            tiles
                .iter()
                .map(|&(shape, ..)| (jolt.color, Look::Jolt(shape)))
        }))
        .collect();
    let mut placed = Vec::new();
    let mut next = 1;
    for comet in comets {
        let look = (comet.color, Look::Comet(comet.lead));
        if let Some(image) = image_for(drawn, &mut out, look, &used) {
            placed.extend(placements(comet, image, &mut next, cell));
        }
    }
    for (jolt, tiles) in &tiles {
        for &(shape, col, cols) in tiles {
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
                    inset: 0,
                });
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
        let _ = write!(
            out,
            "\x1b[{};{}H\x1b_Ga=p,i={},p={},x={},y=0,w={},h={},X={},z=1,C=1,q=2\x1b\\",
            p.row + 1,
            p.col + 1,
            p.image,
            p.id,
            p.crop,
            p.width,
            cell.1,
            p.inset,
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
                inset: 5,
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
            &[comet(phase_at(50.0), vec![0..100])],
            &[],
            CELL,
        );
        assert!(first.contains("a=t,f=32,s=140,v=20"));
        assert!(first.contains("\x1b[4;39H\x1b_Ga=p,"));
        let same = update(
            &mut drawn,
            &[comet(phase_at(50.0), vec![0..100])],
            &[],
            CELL,
        );
        assert_eq!(same, "");
        let moved = update(
            &mut drawn,
            &[comet(phase_at(51.0), vec![0..100])],
            &[],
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
            &[comet(phase_at(50.0), vec![0..100])],
            &[],
            CELL,
        );
        let gone = update(&mut drawn, &[], &[], CELL);
        assert!(gone.contains(&format!("a=d,d=i,i={FIRST_ID},p=1")));
        assert_eq!(update(&mut drawn, &[], &[], CELL), "");
    }

    #[test]
    fn update_starts_over_when_the_cell_size_changes() {
        let mut drawn = Drawn::default();
        update(
            &mut drawn,
            &[comet(phase_at(50.0), vec![0..100])],
            &[],
            CELL,
        );
        let resized = update(
            &mut drawn,
            &[comet(phase_at(50.0), vec![0..100])],
            &[],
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
            let out = update(&mut drawn, &[c], &[], CELL);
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
        update(&mut drawn, std::slice::from_ref(&c), &[], CELL);
        c.lead = 3;
        let out = update(&mut drawn, std::slice::from_ref(&c), &[], CELL);
        assert!(out.contains(&format!("a=t,f=32,s=140,v=20,i={}", FIRST_ID + 1)));
        assert!(out.contains(&format!("a=d,d=i,i={FIRST_ID},p=1")));
        c.lead = STEPS;
        let back = update(&mut drawn, std::slice::from_ref(&c), &[], CELL);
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
        let out = update(&mut drawn, &[], &[jolt(0, vec![10..20])], CELL);
        assert!(out.contains("a=t,f=32,s=160,v=20"));
        assert!(out.contains("\x1b[4;11H\x1b_Ga=p,"));
        assert!(out.contains("x=0,y=0,w=100,h=20,X=0"));
        let same = update(&mut drawn, &[], &[jolt(0, vec![10..20])], CELL);
        assert_eq!(same, "");
        let gone = update(&mut drawn, &[], &[], CELL);
        assert!(gone.contains(&format!("a=d,d=i,i={FIRST_ID},p=1")));
    }
}
