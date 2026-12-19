//! One-shot effects drawn over the rendered frame and dropped when they
//! finish.

use std::hash::{BuildHasher, Hasher, RandomState};
use std::time::{Duration, Instant};

use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use tachyonfx::{Effect, EffectTimer, Interpolation, RefCount, fx, ref_count};

use crate::server::config::AttachStyle;
use crate::server::layout::WindowId;
use crate::server::palette::{self, Palette, TermColors};

const DIM_FADE: (u32, Interpolation) = (300, Interpolation::QuadOut);
const ZOOM: (u32, Interpolation) = (200, Interpolation::QuadOut);
const MATERIALIZE: (u32, Interpolation) = (400, Interpolation::QuadOut);
const RAIN: (u32, Interpolation) = (2000, Interpolation::Linear);
/// The share of the rain's run a column may wait before its stream starts.
const RAIN_STAGGER: f32 = 0.35;
/// The shares of the rain's run the fastest and slowest streams take to
/// pass down the screen.
const RAIN_FALL: (f32, f32) = (0.35, 0.6);
/// The shortest and longest trails behind a stream's head, in rows.
const RAIN_TRAIL: (f32, f32) = (8.0, 20.0);
/// The most decoy streams falling ahead of a column's revealing one.
const RAIN_DECOYS: u32 = 2;
/// The shortest and longest a scrambled glyph holds before changing.
const RAIN_GLYPH_MS: (f32, f32) = (50.0, 300.0);
/// How often a revealed cell may flash bold.
const RAIN_FLICKER_MS: f32 = 70.0;
/// The chance a revealed cell flashes bold in any flicker period.
const RAIN_FLICKER: f32 = 0.02;
/// Digits and symbols scrambled glyphs draw from besides half-width
/// katakana.
const RAIN_SYMBOLS: &[u8] = b"0123456789:.=*+-<>|\"";
const KATAKANA: (u32, u32) = (0xFF66, 56);
const CRT: (u32, Interpolation) = (700, Interpolation::Linear);
/// The share of the CRT's run the line takes to open to the edges.
const CRT_OPEN: f32 = 0.4;
/// How far toward white the frame blooms at its brightest.
const CRT_BLOOM: f32 = 0.6;
const TYPEWRITER: (u32, Interpolation) = (1500, Interpolation::Linear);
/// The quickest and slowest a cell types, relative to the mean.
const TYPEWRITER_PACE: (f32, f32) = (0.3, 1.7);
const DECRYPT: (u32, Interpolation) = (1200, Interpolation::Linear);
/// The earliest and latest shares of the run a cell locks.
const DECRYPT_LOCK: (f32, f32) = (0.1, 0.95);
const GLITCH: (u32, Interpolation) = (700, Interpolation::Linear);
const GLITCH_BURST_MS: f32 = 70.0;
/// The share of the run after which every row stays in place.
const GLITCH_CALM: f32 = 0.75;
/// The chance a row shifts in the first burst, tapering to none.
const GLITCH_ROWS: f32 = 0.3;
const GLITCH_SHIFT: f32 = 8.0;
const GLITCH_MAGENTA: Color = Color::Rgb(255, 60, 220);
const GLITCH_CYAN: Color = Color::Rgb(40, 230, 255);
const BURN: (u32, Interpolation) = (1200, Interpolation::Linear);
/// The share of the run the fire front takes to climb the screen.
const BURN_RISE: f32 = 0.6;
/// How unevenly the front climbs, as a share of the run.
const BURN_RAGGED: f32 = 0.15;
/// The share of the run a cell takes to cool.
const BURN_COOL: f32 = 0.25;
const EMBER: (u8, u8, u8) = (255, 110, 20);
const EMBER_HOT: (u8, u8, u8) = (255, 236, 170);
const WHITE: (u8, u8, u8) = (255, 255, 255);

/// A buffer a transition draws a window from: live for a window growing,
/// a snapshot for one shrinking.
pub type Frame = RefCount<Buffer>;

pub struct Zoom {
    pub window: WindowId,
    from: Rect,
    to: Rect,
    frame: Frame,
    pub live: bool,
    effect: Effect,
}

impl Zoom {
    pub fn rect(&self) -> Rect {
        let alpha = self.effect.timer().map_or(1.0, |t| t.alpha());
        lerp(self.from, self.to, alpha)
    }
}

#[derive(Default)]
pub struct Transitions {
    dims: Vec<(WindowId, Effect)>,
    zoom: Option<Zoom>,
    materialize: Option<Effect>,
    last: Option<Instant>,
}

impl Transitions {
    pub fn running(&self) -> bool {
        !self.dims.is_empty() || self.zoom.is_some() || self.materialize.is_some()
    }

    pub fn tick(&mut self, now: Instant) {
        let delta = self
            .last
            .map_or(Duration::ZERO, |last| now.saturating_duration_since(last));
        self.last = Some(now);
        for effect in self.effects_mut() {
            if let Some(timer) = effect.timer_mut() {
                timer.process(delta);
            }
        }
    }

    pub fn prune(&mut self) -> bool {
        let before = self.count();
        self.dims.retain(|(_, e)| !e.done());
        if self.zoom.as_ref().is_some_and(|z| z.effect.done()) {
            self.zoom = None;
        }
        if self.materialize.as_ref().is_some_and(|e| e.done()) {
            self.materialize = None;
        }
        if !self.running() {
            self.last = None;
        }
        self.count() != before
    }

    fn count(&self) -> usize {
        self.dims.len() + self.zoom.iter().count() + self.materialize.iter().count()
    }

    fn effects_mut(&mut self) -> impl Iterator<Item = &mut Effect> {
        self.dims
            .iter_mut()
            .map(|(_, e)| e)
            .chain(self.zoom.iter_mut().map(|z| &mut z.effect))
            .chain(self.materialize.iter_mut())
    }

    /// The clock stops between transitions, so a new one never starts with
    /// a stale delta.
    fn start(&mut self) {
        if !self.running() {
            self.last = Some(Instant::now());
        }
    }

    pub fn dim(&mut self, window: WindowId, palette: Palette, colors: TermColors) {
        self.start();
        self.undim(window);
        let effect = fx::effect_fn_buf((), timer(DIM_FADE), move |_, ctx, buf| {
            let factor = 1.0 - (1.0 - palette::DIM) * ctx.alpha();
            palette::fade(buf, ctx.area, &palette, &colors, factor);
        });
        self.dims.push((window, effect));
    }

    pub fn undim(&mut self, window: WindowId) {
        self.dims.retain(|(id, _)| *id != window);
    }

    /// Whether a transition is moving cells about, as a dim's fade
    /// doesn't.
    pub fn covering(&self) -> bool {
        self.zoom.is_some() || self.materialize.is_some()
    }

    /// How far `window`'s fade into its dimmed shade has come, of 1, if
    /// one is under way.
    pub fn dim_alpha(&self, window: WindowId) -> Option<f32> {
        let (_, effect) = self.dims.iter().find(|(id, _)| *id == window)?;
        Some(effect.timer().map_or(1.0, |t| t.alpha()))
    }

    pub fn dim_mut(&mut self, window: WindowId) -> Option<&mut Effect> {
        self.dims
            .iter_mut()
            .find(|(id, _)| *id == window)
            .map(|(_, e)| e)
    }

    pub fn zoom(&mut self, window: WindowId, from: Rect, to: Rect, snapshot: Option<Buffer>) {
        self.start();
        let live = snapshot.is_none();
        let frame = ref_count(snapshot.unwrap_or_else(|| Buffer::empty(to)));
        let effect = {
            let frame = frame.clone();
            fx::effect_fn_buf((), timer(ZOOM), move |_, ctx, buf| {
                let frame = frame.borrow();
                let rect = lerp(from, to, ctx.alpha());
                let anchor = frame.area;
                blit(
                    &frame,
                    buf,
                    rect,
                    i32::from(rect.x) - i32::from(anchor.x),
                    i32::from(rect.y) - i32::from(anchor.y),
                );
            })
        };
        self.zoom = Some(Zoom {
            window,
            from,
            to,
            frame,
            live,
            effect,
        });
    }

    pub fn zoom_state(&self) -> Option<&Zoom> {
        self.zoom.as_ref()
    }

    /// The buffer `window` renders into instead of the screen while a
    /// transition draws it from there.
    pub fn live(&self, window: WindowId) -> Option<Frame> {
        self.zoom
            .as_ref()
            .filter(|z| z.window == window && z.live)
            .map(|z| z.frame.clone())
    }

    pub fn forget(&mut self, window: WindowId) {
        self.undim(window);
        if self.zoom.as_ref().is_some_and(|z| z.window == window) {
            self.zoom = None;
        }
    }

    pub fn overlay(&mut self, buf: &mut Buffer) {
        if let Some(zoom) = &mut self.zoom {
            let area = buf.area;
            zoom.effect.process(Duration::ZERO, buf, area);
        }
    }

    pub fn materialize(&mut self, style: AttachStyle, palette: Palette, colors: TermColors) {
        let shades = Shades::new(&palette, &colors);
        let effect = match style {
            AttachStyle::None => return,
            AttachStyle::Coalesce => fx::coalesce_from(Style::reset(), timer(MATERIALIZE)),
            AttachStyle::Rain => rain(palette, colors),
            AttachStyle::Crt => crt(shades, colors),
            AttachStyle::Typewriter => typewriter(shades),
            AttachStyle::Decrypt => decrypt(shades),
            AttachStyle::Glitch => glitch(seed()),
            AttachStyle::Burn => burn(shades, colors),
        };
        self.start();
        self.materialize = Some(effect);
    }

    pub fn materializing(&self) -> bool {
        self.materialize.is_some()
    }

    /// Runs last, over the finished frame, chrome included.
    pub fn reveal(&mut self, buf: &mut Buffer) {
        if let Some(effect) = &mut self.materialize {
            let area = buf.area;
            effect.process(Duration::ZERO, buf, area);
        }
    }
}

/// Different on every call.
fn seed() -> u32 {
    RandomState::new().build_hasher().finish() as u32
}

fn timer((ms, interpolation): (u32, Interpolation)) -> EffectTimer {
    EffectTimer::from_ms(ms, interpolation)
}

/// A stream of glyphs falling down one column: its head `head` rows below
/// the top, trailed by `trail` rows of glyphs.
struct Stream {
    delay: f32,
    head: f32,
    trail: f32,
}

impl Stream {
    /// `salt` picks the stream; it starts at most `latest` into the run.
    fn new(x: u16, salt: u32, latest: f32, alpha: f32, rows: f32) -> Self {
        let (fastest, slowest) = RAIN_FALL;
        let (shortest, longest) = RAIN_TRAIL;
        let delay = latest * noise(x, 0, salt);
        let fill = fastest + (slowest - fastest) * noise(x, 0, salt + 1);
        let trail = shortest + (longest - shortest) * noise(x, 0, salt + 2);
        Stream {
            delay,
            head: (alpha - delay) / fill * (rows + trail),
            trail,
        }
    }
}

/// Each column's cells stay in place while a stream falls down it: a
/// bright head, then a fading trail of changing glyphs that settle into
/// the cells beneath. Decoy streams fall ahead of it over blank cells.
fn rain(palette: Palette, colors: TermColors) -> Effect {
    let (ms, _) = RAIN;
    fx::effect_fn_buf((), timer(RAIN), move |_, ctx, buf| {
        let area = ctx.area;
        let alpha = ctx.alpha();
        let rows = f32::from(area.height);
        let elapsed = alpha * ms as f32;
        let period = elapsed / RAIN_FLICKER_MS;
        let accent = colors.rgb(palette.accent).unwrap_or((0, 205, 0));
        let bg = colors
            .bg
            .or_else(|| colors.rgb(palette.bg))
            .unwrap_or((0, 0, 0));
        let lead = mix(accent, (255, 255, 255), 0.8);
        let source = buf.clone();
        for x in area.left()..area.right() {
            let reveal = Stream::new(x, 0, RAIN_STAGGER, alpha, rows);
            let decoys: Vec<Stream> = (0..(noise(x, 0, 10) * (RAIN_DECOYS + 1) as f32) as u32)
                .map(|i| Stream::new(x, 20 + 3 * i, reveal.delay, alpha, rows))
                .collect();
            let glyph_color = |behind: f32, trail: f32| {
                if behind < 1.0 {
                    (lead, true)
                } else {
                    (mix(accent, bg, 0.85 * behind / trail), false)
                }
            };
            for y in area.top()..area.bottom() {
                let pos = Position::new(x, y);
                let row = f32::from(y - area.top());
                let scrambles = scrambles(&source, pos);
                let behind = reveal.head - row;
                if behind >= reveal.trail {
                    if alpha < 1.0 && noise(x, y, 2000 + period as u32) < RAIN_FLICKER {
                        buf[pos].modifier.insert(Modifier::BOLD);
                    }
                } else if behind > 0.0 {
                    let settle = reveal.trail * (0.3 + 0.6 * noise(x, y, 4));
                    if scrambles && behind < settle {
                        let (color, bold) = glyph_color(behind, reveal.trail);
                        draw_glyph(&mut buf[pos], glyph(x, y, elapsed), color, bold);
                    } else {
                        let settled = ((behind - settle) / (reveal.trail - settle)).max(0.0);
                        dim_cell(buf, pos, &palette, &colors, 0.25 + 0.75 * settled);
                    }
                } else {
                    buf[pos].reset();
                    let decoy = decoys
                        .iter()
                        .map(|d| (d.head - row, d.trail))
                        .find(|&(behind, trail)| behind > 0.0 && behind < trail);
                    if let Some((behind, trail)) = decoy.filter(|_| scrambles) {
                        let (color, bold) = glyph_color(behind, trail);
                        draw_glyph(&mut buf[pos], glyph(x, y, elapsed), color, bold);
                    }
                }
            }
        }
    })
}

/// The colors a cell drawn in the terminal's defaults actually shows.
#[derive(Clone, Copy)]
struct Shades {
    fg: (u8, u8, u8),
    bg: (u8, u8, u8),
    accent: (u8, u8, u8),
}

impl Shades {
    fn new(palette: &Palette, colors: &TermColors) -> Self {
        Shades {
            fg: colors
                .fg
                .or_else(|| colors.rgb(palette.fg))
                .unwrap_or((229, 229, 229)),
            bg: colors
                .bg
                .or_else(|| colors.rgb(palette.bg))
                .unwrap_or((0, 0, 0)),
            accent: colors.rgb(palette.accent).unwrap_or((0, 205, 0)),
        }
    }
}

/// Moves a cell's foreground `fg_t` and background `bg_t` of the way to
/// `to`; a zero share leaves that color untouched.
fn tint(
    cell: &mut Cell,
    colors: &TermColors,
    shades: &Shades,
    to: (u8, u8, u8),
    fg_t: f32,
    bg_t: f32,
) {
    if fg_t > 0.0 {
        cell.fg = mix(colors.rgb(cell.fg).unwrap_or(shades.fg), to, fg_t);
    }
    if bg_t > 0.0 {
        cell.bg = mix(colors.rgb(cell.bg).unwrap_or(shades.bg), to, bg_t);
    }
}

/// A bright line across the middle opens to the top and bottom, the frame
/// blooming as it reaches them and fading back to its own colors.
fn crt(shades: Shades, colors: TermColors) -> Effect {
    fx::effect_fn_buf((), timer(CRT), move |_, ctx, buf| {
        let area = ctx.area;
        if area.is_empty() {
            return;
        }
        let alpha = ctx.alpha();
        let open = (alpha / CRT_OPEN).min(1.0);
        let bloom = if alpha < CRT_OPEN {
            open
        } else {
            1.0 - (alpha - CRT_OPEN) / (1.0 - CRT_OPEN)
        };
        let mid = f32::from(area.height - 1) / 2.0;
        let reach = 0.5 + mid * open;
        for pos in area.positions() {
            let off = (f32::from(pos.y - area.top()) - mid).abs();
            let cell = &mut buf[pos];
            if off > reach {
                cell.reset();
            } else if open < 1.0 && reach - off < 1.0 {
                tint(cell, &colors, &shades, WHITE, 0.4, 0.4);
            } else {
                let t = CRT_BLOOM * bloom;
                tint(cell, &colors, &shades, WHITE, t, t * 0.3);
            }
        }
    })
}

/// Blank cells take no time, so the cursor skips line ends and
/// indentation.
fn type_time(cell: &Cell, pos: Position) -> f32 {
    if cell.symbol() == " " && cell.bg == Color::Reset {
        return 0.0;
    }
    let (quickest, slowest) = TYPEWRITER_PACE;
    quickest + (slowest - quickest) * noise(pos.x, pos.y, 30)
}

/// Types the frame out row by row behind a cursor block.
fn typewriter(shades: Shades) -> Effect {
    let (r, g, b) = shades.accent;
    fx::effect_fn_buf((), timer(TYPEWRITER), move |_, ctx, buf| {
        let area = ctx.area;
        let total: f32 = area.positions().map(|p| type_time(&buf[p], p)).sum();
        let typed = ctx.alpha() * total;
        let mut elapsed = 0.0;
        let mut cursor = false;
        for pos in area.positions() {
            let time = type_time(&buf[pos], pos);
            elapsed += time;
            if elapsed <= typed {
                continue;
            }
            let cell = &mut buf[pos];
            cell.reset();
            if !cursor && time > 0.0 {
                cell.bg = Color::Rgb(r, g, b);
                cursor = true;
            }
        }
    })
}

/// Every character churns through glyphs until it locks; blank cells stay
/// blank.
fn decrypt(shades: Shades) -> Effect {
    let (ms, _) = DECRYPT;
    let color = mix(shades.accent, shades.bg, 0.4);
    fx::effect_fn_buf((), timer(DECRYPT), move |_, ctx, buf| {
        let alpha = ctx.alpha();
        let elapsed = alpha * ms as f32;
        let (earliest, latest) = DECRYPT_LOCK;
        let source = buf.clone();
        for pos in ctx.area.positions() {
            if source[pos].symbol() == " "
                || alpha >= earliest + (latest - earliest) * noise(pos.x, pos.y, 40)
            {
                continue;
            }
            if scrambles(&source, pos) {
                draw_glyph(&mut buf[pos], cipher(pos.x, pos.y, elapsed), color, false);
            } else {
                buf[pos].reset();
            }
        }
    })
}

/// Random rows jump sideways in bursts, trailed by magenta and cyan
/// copies, until the frame settles in place. `seed` picks the rows.
fn glitch(seed: u32) -> Effect {
    let (ms, _) = GLITCH;
    let salt = move |n: u32| seed.wrapping_add(n);
    fx::effect_fn_buf((), timer(GLITCH), move |_, ctx, buf| {
        let alpha = ctx.alpha();
        if alpha >= GLITCH_CALM {
            return;
        }
        let burst = (alpha * ms as f32 / GLITCH_BURST_MS) as u32;
        let chance = GLITCH_ROWS * (1.0 - alpha / GLITCH_CALM);
        let source = buf.clone();
        for y in ctx.area.top()..ctx.area.bottom() {
            if noise(y, 0, salt(600 + burst)) >= chance {
                continue;
            }
            let dx = 1 + (noise(y, 0, salt(700 + burst)) * GLITCH_SHIFT) as i32;
            let dx = if noise(y, 1, salt(700 + burst)) < 0.5 {
                -dx
            } else {
                dx
            };
            shift_row(&source, buf, y, dx);
        }
    })
}

/// Row `y` of `source` drawn `dx` cells over, with a magenta copy one
/// cell further right and a cyan one cell further left showing in its
/// gaps.
fn shift_row(source: &Buffer, buf: &mut Buffer, y: u16, dx: i32) {
    let area = source.area;
    let at = |x: i32| {
        u16::try_from(x)
            .ok()
            .map(|x| Position::new(x, y))
            .filter(|&p| area.contains(p))
    };
    for x in area.left()..area.right() {
        let last = x + 1 >= area.right();
        buf[Position::new(x, y)] = match at(i32::from(x) - dx) {
            Some(from) if !(last && width(&source[from]) > 1) => source[from].clone(),
            _ => Cell::EMPTY,
        };
    }
    for x in area.left()..area.right() {
        let pos = Position::new(x, y);
        if buf[pos].symbol() != " " || !scrambles(buf, pos) {
            continue;
        }
        let fringe = [(-1, GLITCH_MAGENTA), (1, GLITCH_CYAN)]
            .into_iter()
            .filter_map(|(off, color)| Some((at(i32::from(x) - dx + off)?, color)))
            .find(|&(from, _)| source[from].symbol() != " " && scrambles(source, from));
        if let Some((from, color)) = fringe {
            let cell = &mut buf[pos];
            cell.set_symbol(source[from].symbol()).set_fg(color);
        }
    }
}

fn width(cell: &Cell) -> usize {
    Span::raw(cell.symbol()).width()
}

/// A fire front climbs from the bottom, each cell igniting as a bright
/// ember that cools to its own colors.
fn burn(shades: Shades, colors: TermColors) -> Effect {
    fx::effect_fn_buf((), timer(BURN), move |_, ctx, buf| {
        let area = ctx.area;
        let alpha = ctx.alpha();
        let span = f32::from(area.height.saturating_sub(1).max(1));
        for pos in area.positions() {
            let climb = f32::from(area.bottom() - 1 - pos.y) / span;
            let ignite = BURN_RISE * climb + BURN_RAGGED * noise(pos.x, pos.y, 50);
            let cell = &mut buf[pos];
            if alpha < ignite {
                cell.reset();
                continue;
            }
            let heat = 1.0 - (alpha - ignite) / BURN_COOL;
            if heat > 0.0 {
                let ember = blend(EMBER, EMBER_HOT, heat);
                tint(cell, &colors, &shades, ember, heat, heat * 0.5);
            }
        }
    })
}

/// Wide characters, and the cells they cover, keep their place in the
/// grid.
fn scrambles(buf: &Buffer, pos: Position) -> bool {
    let narrow = |pos: Position| Span::raw(buf[pos].symbol()).width() <= 1;
    narrow(pos) && (pos.x == buf.area.left() || narrow(Position::new(pos.x - 1, pos.y)))
}

fn draw_glyph(cell: &mut Cell, ch: char, color: Color, bold: bool) {
    cell.reset();
    cell.set_char(ch).set_fg(color);
    if bold {
        cell.modifier.insert(Modifier::BOLD);
    }
}

/// The glyph at a cell `elapsed` ms into the run; each cell changes on its
/// own interval, most holding a while and a few churning.
fn glyph(x: u16, y: u16, elapsed: f32) -> char {
    let count = KATAKANA.1 as usize + RAIN_SYMBOLS.len();
    nth_glyph((churn(x, y, elapsed) * count as f32) as usize % count)
}

/// A printable ASCII glyph, changing on the same intervals as `glyph`.
fn cipher(x: u16, y: u16, elapsed: f32) -> char {
    let count = b'~' - b'!' + 1;
    char::from(b'!' + (churn(x, y, elapsed) * f32::from(count)) as u8 % count)
}

/// In `0..1`, changing on the cell's own interval.
fn churn(x: u16, y: u16, elapsed: f32) -> f32 {
    let (shortest, longest) = RAIN_GLYPH_MS;
    let slow = 1.0 - (1.0 - noise(x, y, 5)).powi(2);
    let interval = shortest + (longest - shortest) * slow;
    let step = (elapsed / interval + noise(x, y, 3)) as u32;
    noise(x, y, 1000 + step)
}

fn nth_glyph(i: usize) -> char {
    let (first, count) = KATAKANA;
    match RAIN_SYMBOLS.get(i.wrapping_sub(count as usize)) {
        Some(&symbol) => char::from(symbol),
        None => char::from_u32(first + i as u32).unwrap_or('0'),
    }
}

fn mix(from: (u8, u8, u8), to: (u8, u8, u8), t: f32) -> Color {
    let (r, g, b) = blend(from, to, t);
    Color::Rgb(r, g, b)
}

fn blend((r, g, b): (u8, u8, u8), (r2, g2, b2): (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let m = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t) as u8;
    (m(r, r2), m(g, g2), m(b, b2))
}

/// A default background stays as it is, matching the blank cells below.
fn dim_cell(buf: &mut Buffer, pos: Position, palette: &Palette, colors: &TermColors, factor: f32) {
    let default_bg = buf.cell(pos).is_some_and(|cell| cell.bg == Color::Reset);
    palette::shade(buf, Rect::new(pos.x, pos.y, 1, 1), palette, colors, factor);
    if default_bg && let Some(cell) = buf.cell_mut(pos) {
        cell.bg = Color::Reset;
    }
}

/// In `0..1`, spread so neighboring cells land far apart, and unrelated
/// from one `salt` to the next.
fn noise(x: u16, y: u16, salt: u32) -> f32 {
    let mut hash = (u32::from(x) | u32::from(y) << 16).wrapping_mul(0x9E37_79B1)
        ^ salt.wrapping_mul(0x85EB_CA77);
    hash ^= hash >> 15;
    hash = hash.wrapping_mul(0x85EB_CA6B);
    hash ^= hash >> 13;
    hash = hash.wrapping_mul(0xC2B2_AE35);
    hash ^= hash >> 16;
    (hash >> 8) as f32 / (1u32 << 24) as f32
}

fn blit(src: &Buffer, buf: &mut Buffer, within: Rect, dx: i32, dy: i32) {
    for pos in src.area.positions() {
        let (x, y) = (i32::from(pos.x) + dx, i32::from(pos.y) + dy);
        let Ok(to) = u16::try_from(x).and_then(|x| u16::try_from(y).map(|y| Position::new(x, y)))
        else {
            continue;
        };
        if !within.contains(to) {
            continue;
        }
        if let Some(cell) = buf.cell_mut(to) {
            *cell = src[pos].clone();
        }
    }
}

fn lerp(from: Rect, to: Rect, t: f32) -> Rect {
    let mix = |a: u16, b: u16| (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u16;
    Rect::new(
        mix(from.x, to.x),
        mix(from.y, to.y),
        mix(from.width, to.width),
        mix(from.height, to.height),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filled(area: Rect, ch: char) -> Buffer {
        let mut buf = Buffer::empty(area);
        for pos in area.positions() {
            buf[pos].set_char(ch);
        }
        buf
    }

    fn row(buf: &Buffer, y: u16) -> String {
        (buf.area.left()..buf.area.right())
            .map(|x| buf[Position::new(x, y)].symbol().chars().next().unwrap())
            .collect()
    }

    fn materialize(t: &mut Transitions, style: AttachStyle) {
        t.materialize(style, Palette::DEFAULT, TermColors::default());
    }

    /// Each cell's symbol names its row.
    fn lettered(area: Rect) -> Buffer {
        let mut buf = Buffer::empty(area);
        for pos in area.positions() {
            buf[pos].set_char(char::from_u32(0x41 + u32::from(pos.y)).unwrap());
        }
        buf
    }

    /// The row a lettered cell came from, if it isn't blank or a glyph.
    fn source_row(cell: &Cell) -> Option<u16> {
        let ch = cell.symbol().chars().next()?;
        (ch != ' ' && !is_glyph(cell)).then(|| (u32::from(ch) - 0x41) as u16)
    }

    fn is_glyph(cell: &Cell) -> bool {
        let count = KATAKANA.1 as usize + RAIN_SYMBOLS.len();
        let ch = cell.symbol().chars().next();
        (0..count).any(|i| Some(nth_glyph(i)) == ch)
    }

    /// Cells in each column showing their own content, asserting none
    /// sits below a blank one.
    fn revealed(buf: &Buffer) -> Vec<u16> {
        let area = buf.area;
        (area.left()..area.right())
            .map(|x| {
                let mut blank = false;
                let mut shown = 0;
                for y in area.top()..area.bottom() {
                    let cell = &buf[Position::new(x, y)];
                    if cell.symbol() == " " {
                        blank = true;
                    } else if source_row(cell) == Some(y) {
                        assert!(!blank, "{x},{y} revealed below a blank cell");
                        shown += 1;
                    } else {
                        assert!(is_glyph(cell), "{x},{y} is {:?}", cell.symbol());
                    }
                }
                shown
            })
            .collect()
    }

    fn advance(t: &mut Transitions, ms: u64) {
        let last = t.last.expect("running");
        t.tick(last + Duration::from_millis(ms));
    }

    #[test]
    fn a_zoom_grows_from_its_place_anchored_at_its_corner() {
        let screen = Rect::new(0, 0, 6, 4);
        let mut t = Transitions::default();
        t.zoom(1, Rect::new(3, 2, 3, 2), screen, None);
        let live = t.live(1).unwrap();
        let mut frame = Buffer::empty(screen);
        for pos in screen.positions() {
            frame[pos].set_char(char::from(b'0' + pos.y as u8));
        }
        *live.borrow_mut() = frame;
        let mut buf = filled(screen, '.');
        t.overlay(&mut buf);
        assert_eq!(row(&buf, 2), "...000", "the top row moves with the rect");
        assert_eq!(row(&buf, 3), "...111");
        assert_eq!(row(&buf, 0), "......");
        advance(&mut t, 500);
        let mut buf = filled(screen, '.');
        t.overlay(&mut buf);
        assert_eq!(row(&buf, 0), "000000");
        assert_eq!(row(&buf, 3), "333333");
    }

    #[test]
    fn a_zoom_shrinks_showing_its_snapshot() {
        let screen = Rect::new(0, 0, 6, 4);
        let mut t = Transitions::default();
        t.zoom(1, screen, Rect::new(3, 2, 3, 2), Some(filled(screen, 's')));
        assert!(t.live(1).is_none());
        advance(&mut t, 500);
        let mut buf = filled(screen, '.');
        t.overlay(&mut buf);
        assert_eq!(row(&buf, 0), "......");
        assert_eq!(row(&buf, 2), "...sss");
        assert_eq!(row(&buf, 3), "...sss");
    }

    #[test]
    fn the_dim_fade_ends_at_the_steady_shade() {
        let rect = Rect::new(0, 0, 2, 1);
        let mut t = Transitions::default();
        let colors = TermColors::default();
        t.dim(1, Palette::DEFAULT, colors);
        let mut buf = Buffer::empty(rect);
        buf[Position::new(0, 0)].fg = Color::Rgb(100, 100, 100);
        t.dim_mut(1)
            .unwrap()
            .process(Duration::ZERO, &mut buf, rect);
        assert_eq!(buf[Position::new(0, 0)].fg, Color::Rgb(100, 100, 100));
        advance(&mut t, 1000);
        let mut buf = Buffer::empty(rect);
        buf[Position::new(0, 0)].fg = Color::Rgb(100, 100, 100);
        t.dim_mut(1)
            .unwrap()
            .process(Duration::ZERO, &mut buf, rect);
        let mut steady = Buffer::empty(rect);
        steady[Position::new(0, 0)].fg = Color::Rgb(100, 100, 100);
        palette::fade(&mut steady, rect, &Palette::DEFAULT, &colors, palette::DIM);
        assert_eq!(buf, steady);
        t.undim(1);
        assert!(!t.running());
    }

    #[test]
    fn an_attaching_frame_materializes_cell_by_cell() {
        let screen = Rect::new(0, 0, 8, 4);
        let mut t = Transitions::default();
        materialize(&mut t, AttachStyle::Coalesce);
        let mut buf = filled(screen, 'x');
        buf[Position::new(0, 0)].bg = Color::Red;
        t.reveal(&mut buf);
        assert!(
            screen
                .positions()
                .all(|p| buf[p].symbol() == " " && buf[p].bg == Color::Reset),
            "starts blank, backgrounds included"
        );
        advance(&mut t, 200);
        let mut buf = filled(screen, 'x');
        t.reveal(&mut buf);
        let shown = screen
            .positions()
            .filter(|&p| buf[p].symbol() == "x")
            .count();
        assert!(shown > 0 && shown < 32, "part way through: {shown} shown");
        advance(&mut t, 300);
        let mut buf = filled(screen, 'x');
        t.reveal(&mut buf);
        assert!(screen.positions().all(|p| buf[p].symbol() == "x"));
        assert!(t.prune());
        assert!(!t.running());
    }

    #[test]
    fn rain_reveals_each_column_behind_falling_glyphs() {
        let screen = Rect::new(0, 0, 8, 20);
        let mut t = Transitions::default();
        materialize(&mut t, AttachStyle::Rain);
        let bg = |x: u16| {
            if x.is_multiple_of(2) {
                Color::Red
            } else {
                Color::Reset
            }
        };
        let painted = || {
            let mut buf = lettered(screen);
            for pos in screen.positions() {
                buf[pos].fg = Color::Green;
                buf[pos].bg = bg(pos.x);
            }
            buf
        };
        let mut buf = painted();
        t.reveal(&mut buf);
        assert!(
            screen
                .positions()
                .all(|p| buf[p].symbol() == " " && buf[p].bg == Color::Reset),
            "starts blank, backgrounds included"
        );
        advance(&mut t, 800);
        let mut buf = painted();
        t.reveal(&mut buf);
        let shown = revealed(&buf);
        assert!(shown.windows(2).any(|w| w[0] != w[1]), "columns stagger");
        let glyphs: Vec<&Cell> = screen
            .positions()
            .map(|p| &buf[p])
            .filter(|c| is_glyph(c))
            .collect();
        assert!(glyphs.len() > 1, "glyphs falling: {shown:?}");
        assert!(
            glyphs.iter().any(|c| c.modifier.contains(Modifier::BOLD)),
            "bold heads"
        );
        assert!(
            glyphs
                .iter()
                .all(|c| c.fg != Color::Green && c.bg == Color::Reset),
            "glyphs in the rain's colors"
        );
        advance(&mut t, 1500);
        let mut buf = painted();
        t.reveal(&mut buf);
        assert_eq!(buf, painted());
        assert!(t.prune());
        assert!(!t.running());
    }

    #[test]
    fn a_rain_head_falls_through_changing_glyphs() {
        let screen = Rect::new(0, 0, 1, 40);
        let mut t = Transitions::default();
        materialize(&mut t, AttachStyle::Rain);
        let mut heads = Vec::new();
        let mut changed = false;
        let mut last = lettered(screen);
        for _ in 0..150 {
            advance(&mut t, 16);
            let mut buf = lettered(screen);
            t.reveal(&mut buf);
            revealed(&buf);
            let mut trail = (screen.top()..screen.bottom())
                .map(|y| Position::new(0, y))
                .filter(|&p| is_glyph(&buf[p]));
            heads.extend(
                trail
                    .clone()
                    .find(|&p| buf[p].modifier.contains(Modifier::BOLD)),
            );
            changed |= trail.any(|p| {
                !buf[p].modifier.contains(Modifier::BOLD)
                    && is_glyph(&last[p])
                    && !last[p].modifier.contains(Modifier::BOLD)
                    && last[p].symbol() != buf[p].symbol()
            });
            last = buf;
        }
        heads.dedup();
        assert!(heads.len() >= 3, "frames falling: {heads:?}");
        assert!(heads.is_sorted_by_key(|p| p.y), "moves down: {heads:?}");
        assert!(changed, "trail glyphs change in place");
    }

    #[test]
    fn rain_glyphs_change_at_different_rates() {
        let changes: Vec<usize> = (0..20)
            .map(|x| {
                let glyphs: Vec<char> = (0..3000).map(|ms| glyph(x, 0, ms as f32)).collect();
                glyphs.windows(2).filter(|w| w[0] != w[1]).count()
            })
            .collect();
        let (fewest, most) = (changes.iter().min(), changes.iter().max());
        assert!(
            most.unwrap() >= &(2 * fewest.unwrap()),
            "glyphs change in step: {changes:?}"
        );
    }

    #[test]
    fn rain_columns_reveal_at_different_speeds() {
        let screen = Rect::new(0, 0, 40, 40);
        let mut t = Transitions::default();
        materialize(&mut t, AttachStyle::Rain);
        let mut at = |ms: u64| {
            advance(&mut t, ms);
            let mut buf = lettered(screen);
            t.reveal(&mut buf);
            revealed(&buf)
        };
        let (before, after) = (at(900), at(200));
        let risen: Vec<u16> = before
            .iter()
            .zip(&after)
            .filter(|&(&a, &b)| a > 0 && b < screen.height)
            .map(|(&a, &b)| b - a)
            .collect();
        assert!(risen.len() > 1, "columns part way down: {risen:?}");
        assert!(
            risen.iter().max() > risen.iter().min(),
            "rows revealed in the same time: {risen:?}"
        );
    }

    #[test]
    fn rain_leaves_wide_characters_unscrambled() {
        let screen = Rect::new(0, 0, 4, 30);
        let mut t = Transitions::default();
        materialize(&mut t, AttachStyle::Rain);
        let mut glyphs = [0; 4];
        for _ in 0..100 {
            advance(&mut t, 16);
            let mut buf = Buffer::empty(screen);
            for y in screen.top()..screen.bottom() {
                buf.set_string(0, y, "日ab", Style::default());
            }
            t.reveal(&mut buf);
            for pos in screen.positions() {
                glyphs[usize::from(pos.x)] += usize::from(is_glyph(&buf[pos]));
            }
        }
        assert_eq!(glyphs[..2], [0, 0], "glyphs over the wide cell");
        assert!(glyphs[2] > 0, "glyphs beside it");
    }

    /// Steps `style` through its run, returning each frame it draws over
    /// `frame`.
    fn frames(style: AttachStyle, frame: &Buffer, ms: u64) -> Vec<Buffer> {
        let mut t = Transitions::default();
        materialize(&mut t, style);
        let reveal = |t: &mut Transitions| {
            let mut buf = frame.clone();
            t.reveal(&mut buf);
            buf
        };
        let mut out = vec![reveal(&mut t)];
        while t.running() {
            advance(&mut t, ms);
            out.push(reveal(&mut t));
            t.prune();
        }
        out
    }

    fn painted(area: Rect) -> Buffer {
        let mut buf = lettered(area);
        for pos in area.positions() {
            buf[pos].fg = Color::Rgb(100, 100, 100);
        }
        buf
    }

    fn blank_rows(buf: &Buffer) -> Vec<bool> {
        (buf.area.top()..buf.area.bottom())
            .map(|y| row(buf, y).trim().is_empty())
            .collect()
    }

    #[test]
    fn the_none_style_draws_the_frame_at_once() {
        let mut t = Transitions::default();
        materialize(&mut t, AttachStyle::None);
        assert!(!t.running());
    }

    #[test]
    fn crt_opens_from_the_middle_row_and_blooms() {
        let frame = painted(Rect::new(0, 0, 6, 11));
        let frames = frames(AttachStyle::Crt, &frame, 16);
        let first = blank_rows(&frames[0]);
        assert_eq!(first.iter().filter(|b| !**b).count(), 1);
        assert!(!first[5], "middle row lit: {first:?}");
        let mut open = 1;
        for buf in &frames {
            let shown = blank_rows(buf);
            let lit: Vec<usize> = (0..11).filter(|&y| !shown[y]).collect();
            assert_eq!(lit.len() % 2, 1, "symmetric: {lit:?}");
            assert_eq!(lit[lit.len() / 2], 5, "centered: {lit:?}");
            assert!(lit.len() >= open, "never closes: {lit:?}");
            open = lit.len();
        }
        let bloomed = frames.iter().any(|buf| {
            buf.area
                .positions()
                .all(|p| buf[p].symbol() == frame[p].symbol())
                && buf[Position::new(0, 0)].fg != frame[Position::new(0, 0)].fg
        });
        assert!(bloomed, "brightens once open");
        assert_eq!(frames.last().unwrap(), &frame);
    }

    #[test]
    fn typewriter_types_rows_in_order_behind_a_cursor() {
        let area = Rect::new(0, 0, 30, 4);
        let mut frame = painted(area);
        frame.set_string(20, 1, "          ", Style::default());
        let frames = frames(AttachStyle::Typewriter, &frame, 1);
        let text: Vec<Position> = area
            .positions()
            .filter(|&p| frame[p].symbol() != " ")
            .collect();
        let mut shown_at = vec![None; text.len()];
        for (i, buf) in frames.iter().enumerate() {
            let cursors: Vec<Position> = area
                .positions()
                .filter(|&p| buf[p].bg != Color::Reset)
                .collect();
            assert!(cursors.len() <= 1, "one cursor: {cursors:?}");
            let typed: Vec<bool> = text.iter().map(|&p| buf[p] == frame[p]).collect();
            let end = typed.iter().position(|&t| !t).unwrap_or(text.len());
            assert!(typed[end..].iter().all(|&t| !t), "typed in order");
            assert!(
                cursors.iter().all(|&p| p == text[end]),
                "cursor at the edge"
            );
            for (at, &shown) in shown_at.iter_mut().zip(&typed) {
                if shown && at.is_none() {
                    *at = Some(i);
                }
            }
        }
        let times: Vec<usize> = shown_at.into_iter().flatten().collect();
        let gaps: Vec<usize> = times.windows(2).map(|w| w[1] - w[0]).collect();
        let (least, most) = (gaps.iter().min().unwrap(), gaps.iter().max().unwrap());
        assert!(*most >= 3 * (*least).max(1), "even pace: {gaps:?}");
        assert_eq!(frames.last().unwrap(), &frame);
    }

    #[test]
    fn decrypt_churns_each_character_until_it_locks() {
        let area = Rect::new(0, 0, 10, 6);
        let mut frame = filled(area, 'é');
        frame.set_string(0, 0, "日", Style::default());
        frame.set_string(2, 3, "    ", Style::default());
        let blank = |p: &Position| p.y == 3 && (2..6).contains(&p.x);
        let frames = frames(AttachStyle::Decrypt, &frame, 16);
        let ascii = |c: &Cell| c.symbol().chars().all(|c| c.is_ascii_graphic());
        assert!(
            area.positions()
                .filter(|p| p.y > 0 && !blank(p))
                .all(|p| ascii(&frames[0][p])),
            "starts fully scrambled"
        );
        assert!(
            frames
                .iter()
                .all(|b| area.positions().filter(blank).all(|p| b[p].symbol() == " ")),
            "blanks stay blank"
        );
        let mid = &frames[frames.len() / 2];
        let locked = area.positions().filter(|&p| mid[p].symbol() == "é").count();
        assert!(locked > 0 && locked < 55, "part locked: {locked}");
        assert!(
            frames
                .iter()
                .all(|b| !ascii(&b[Position::new(0, 0)]) && !ascii(&b[Position::new(1, 0)]))
        );
        assert!(
            frames.windows(2).any(|w| {
                let p = Position::new(5, 5);
                ascii(&w[0][p]) && ascii(&w[1][p]) && w[0][p].symbol() != w[1][p].symbol()
            }),
            "glyphs change"
        );
        assert_eq!(frames.last().unwrap(), &frame);
    }

    #[test]
    fn glitch_shifts_rows_with_color_fringes() {
        let area = Rect::new(0, 0, 20, 30);
        let mut frame = Buffer::empty(area);
        for y in 0..30 {
            frame.set_string(5, y, "ab日cd", Style::default());
        }
        let frames = frames(AttachStyle::Glitch, &frame, 16);
        let shifted = frames
            .iter()
            .flat_map(|b| (0..30).map(move |y| (b, y)))
            .filter(|&(b, y)| row(b, y) != row(&frame, y))
            .count();
        assert!(shifted > 0, "rows shift");
        let fringes = |color| {
            frames
                .iter()
                .flat_map(|b| b.content.iter())
                .any(|c| c.fg == color)
        };
        assert!(fringes(GLITCH_MAGENTA) && fringes(GLITCH_CYAN));
        for buf in &frames {
            for pos in area.positions() {
                if buf[pos].symbol() == "日" {
                    assert!(pos.x + 1 < area.right());
                    assert_eq!(buf[Position::new(pos.x + 1, pos.y)].symbol(), " ");
                }
            }
        }
        assert_eq!(frames.last().unwrap(), &frame);
    }

    #[test]
    fn each_glitch_shifts_its_own_rows() {
        let frame = painted(Rect::new(0, 0, 20, 30));
        assert_ne!(
            frames(AttachStyle::Glitch, &frame, 16),
            frames(AttachStyle::Glitch, &frame, 16)
        );
    }

    #[test]
    fn burn_climbs_from_the_bottom_in_embers() {
        let frame = painted(Rect::new(0, 0, 10, 20));
        let frames = frames(AttachStyle::Burn, &frame, 16);
        let climbing = frames.iter().any(|b| {
            let blank = blank_rows(b);
            blank[0] && !blank[19]
        });
        assert!(climbing, "bottom lit before top");
        let hot = frames.iter().any(|b| {
            b.content
                .iter()
                .any(|c| matches!(c.fg, Color::Rgb(r, _, b) if r > 200 && r > b + 50))
        });
        assert!(hot, "embers glow");
        assert_eq!(frames.last().unwrap(), &frame);
    }

    #[test]
    fn forgetting_a_window_drops_everything_pinned_to_it() {
        let mut t = Transitions::default();
        t.dim(1, Palette::DEFAULT, TermColors::default());
        t.zoom(1, Rect::new(0, 0, 1, 1), Rect::new(0, 0, 2, 2), None);
        t.forget(1);
        assert!(t.dim_mut(1).is_none() && t.live(1).is_none() && t.zoom_state().is_none());
        assert!(!t.running());
    }
}
