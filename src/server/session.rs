//! A session: one layout tree of windows plus the interaction modes a
//! client drives. It outlives client attachments.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::Terminal;
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::crossterm::event::{
    KeyCode as CtKeyCode, KeyEvent, KeyEventKind, KeyModifiers as CtMods,
    MouseButton as CtMouseButton, MouseEvent as CtMouseEvent, MouseEventKind as CtMouseKind,
};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget, Widget};
use ratatui_textarea::TextArea;
use termwiz::cell::{Blink, CellAttributes, Intensity, Underline};
use termwiz::color::ColorAttribute;
use termwiz::input::{KeyCode, Modifiers as KeyModifiers};
use termwiz::surface::CursorVisibility;

use crate::server::agent;
use crate::server::anim::{self, Anim};
use crate::server::config::{self, Config};
use crate::server::ex::{self, ExCommand};
use crate::server::graphics::{self, Comet, Dim, Graphic, Jolt, Tide, Twinkle};
use crate::server::host::{self, HostId, HostLink};
use crate::server::input;
use crate::server::keys::{Command, KeyMatch, KeyTrie};
use crate::server::layout::{self, Dir, Node, Separator, Side, SplitKind, WindowId};
use crate::server::palette::{self, Palette};
use crate::server::persist;
use crate::server::pet;
use crate::server::term::FdBackend;
use crate::server::transition::{Transitions, Zoom};
use crate::server::upgrade;
use crate::server::window::{
    Activity, LastOutput, Notice, Synced, Tab, TabId, Window, content_rect,
};
use crate::server::wire::{
    HubMsg, LayoutSnap, RemoteSessionId, SessionSnap, TabRef, TabUpdate, WindowLayout, WindowSnap,
};
use crate::server::{ServerEvent, SessionId};

/// Minimum window size.
const MIN_COLS: u16 = 10;
const MIN_ROWS: u16 = 3;

const RESIZE_REPEAT: Duration = Duration::from_millis(500);

const MOVE_REPEAT: Duration = Duration::from_millis(500);

const SEND_PREFIX_REPEAT: Duration = Duration::from_millis(500);

/// A consequence the server, not the session, must act on.
pub enum Effect {
    Detach,
    OpenSwitcher,
    OpenGrid,
    OpenFinder,
    /// Create and attach to a session, auto-named when `None`.
    NewSession(Option<String>),
    RenameSession(String),
    /// Kill a named session, or the current one if `None`.
    KillSession(Option<String>),
    /// Re-read the config file and apply it to every session.
    ReloadConfig,
    /// Write one key to the config file, then apply it like a reload.
    SetConfig(String, String),
    /// Adopt a host's sessions by ssh alias.
    Connect(String),
    Disconnect(String),
    Upgrade,
    Copy(String),
    Paste,
    /// Mouse pointer shape, as an OSC 22 name.
    Pointer(&'static str),
    /// Hold this tab as the client's pending yank.
    YankTab(TabId),
    PasteTab,
    ClearYank,
    /// Go to the indicator's tab, which may live in another session.
    GotoIndicator(Indicator),
    /// Jump to the next done or blocked agent tab, across all sessions.
    CycleAgent,
    /// The last window's last tab exited.
    Ended,
}

struct BorderDrag {
    /// Path from the tree root to the dragged split.
    path: Vec<Side>,
    /// A press released without motion is a click on the chrome underneath.
    moved: bool,
}

struct TabDrag {
    window: WindowId,
    index: usize,
    /// The bar's row and each shown badge's columns as the drag began, so
    /// the preview's shifting badges don't move the drop position.
    bar: u16,
    spans: Vec<(usize, std::ops::Range<u16>)>,
    /// The pointer's column at the press.
    grab: u16,
    /// A press released without leaving its badge is a click.
    moved: bool,
    /// The badge whose position the tab would take.
    target: Option<usize>,
}

impl TabDrag {
    fn badge_at(&self, pos: Position) -> Option<usize> {
        (pos.y == self.bar)
            .then(|| self.spans.iter().find(|(_, s)| s.contains(&pos.x)))
            .flatten()
            .map(|(i, _)| *i)
    }

    /// A pointer drifted a few rows below the bar still drops by its column,
    /// and one past either end of the tabs drops at that end.
    fn drop_target(&self, pos: Position) -> Option<usize> {
        if !(self.bar..=self.bar.saturating_add(TAB_DRAG_DRIFT)).contains(&pos.y) {
            return None;
        }
        let ((first, first_span), (last, last_span)) = (self.spans.first()?, self.spans.last()?);
        let target = if pos.x < first_span.start {
            *first
        } else if pos.x >= last_span.end {
            *last
        } else {
            let shift = pos.x as i32 - self.grab as i32;
            return drop_target(&self.spans, self.index, shift);
        };
        (target != self.index).then_some(target)
    }
}

/// A linear text selection in content-relative cell coordinates.
struct Selection {
    window: WindowId,
    start: (u16, u16),
    end: (u16, u16),
    /// Cleared on release. The selection itself can outlive the drag.
    dragging: bool,
}

impl Selection {
    /// Endpoints ordered by (row, col).
    fn normalized(&self) -> ((u16, u16), (u16, u16)) {
        if (self.start.1, self.start.0) <= (self.end.1, self.end.0) {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        }
    }
}

/// The inclusive column span a linear selection covers on `row`.
fn selection_span(row: u16, first: (u16, u16), last: (u16, u16)) -> (u16, u16) {
    let from = if row == first.1 { first.0 } else { 0 };
    let to = if row == last.1 { last.0 } else { u16::MAX };
    (from, to)
}

/// Screen position to content-relative cell, clamped inside `content`.
fn clamp_to_content(pos: Position, content: Rect) -> (u16, u16) {
    if content.width == 0 || content.height == 0 {
        return (0, 0);
    }
    let x = pos.x.clamp(content.left(), content.right() - 1) - content.x;
    let y = pos.y.clamp(content.top(), content.bottom() - 1) - content.y;
    (x, y)
}

/// The engine encodes the event for the program's mouse protocol and turns
/// wheel ticks into arrow keys on the alternate screen.
fn forward_mouse(tab: &mut Tab, mouse: &CtMouseEvent, content: Rect) {
    use wezterm_term::{MouseButton as WzButton, MouseEventKind as WzKind};
    let (kind, button) = match mouse.kind {
        CtMouseKind::Down(b) => (WzKind::Press, wz_button(b)),
        CtMouseKind::Up(b) => (WzKind::Release, wz_button(b)),
        CtMouseKind::Drag(b) => (WzKind::Move, wz_button(b)),
        CtMouseKind::Moved => (WzKind::Move, WzButton::None),
        CtMouseKind::ScrollUp => (WzKind::Press, WzButton::WheelUp(1)),
        CtMouseKind::ScrollDown => (WzKind::Press, WzButton::WheelDown(1)),
        CtMouseKind::ScrollLeft | CtMouseKind::ScrollRight => return,
    };
    let (x, y) = clamp_to_content(Position::new(mouse.column, mouse.row), content);
    tab.mouse_event(wezterm_term::MouseEvent {
        kind,
        x: x as usize,
        y: y as i64,
        x_pixel_offset: 0,
        y_pixel_offset: 0,
        button,
        modifiers: convert_mods(mouse.modifiers),
    });
}

/// Returns whether the wheel scrolled lux's own view of the tab rather
/// than going to the program.
fn wheel(tab: &mut Tab, mouse: &CtMouseEvent, content: Rect) -> bool {
    // On the alternate screen the engine turns wheel ticks into arrow
    // keys.
    if tab.mouse_grabbed() || tab.engine.is_alt_screen_active() {
        forward_mouse(tab, mouse, content);
        return false;
    }
    tab.enter_scroll_mode();
    let delta = if mouse.kind == CtMouseKind::ScrollUp {
        -3
    } else {
        3
    };
    // Reaching the live bottom resumes following, so a stray wheel-down
    // can't trap the view.
    if tab.scroll_by(delta) {
        tab.exit_scroll_mode();
    }
    true
}

fn wz_button(button: CtMouseButton) -> wezterm_term::MouseButton {
    match button {
        CtMouseButton::Left => wezterm_term::MouseButton::Left,
        CtMouseButton::Right => wezterm_term::MouseButton::Right,
        CtMouseButton::Middle => wezterm_term::MouseButton::Middle,
    }
}

/// A window control in the tab bar.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Control {
    Minimize,
    Maximize,
    Exit,
}

/// Three control glyphs, each led by a space.
const CONTROLS_WIDTH: u16 = 6;

/// Truncation stops here, ellipsis included; past it the bar scrolls.
const MIN_NAME_WIDTH: usize = 8;

/// Rows below a tab bar a tab drag may stray and still drop.
const TAB_DRAG_DRIFT: u16 = 4;

struct TabBadge {
    index: usize,
    active: bool,
    name: String,
    yanked: bool,
    activity: Option<Activity>,
    agent: Option<agent::Visual>,
    /// Columns in the bar, for hit-tests. Must match render_tab_bar's layout.
    span: std::ops::Range<u16>,
}

/// What the tab bar's horizontal rule shows while the window is focused.
#[derive(Clone, Copy)]
enum Rule {
    Plain,
    Progress {
        percent: u8,
        color: Color,
    },
    /// `tide` is the clock a waiting tab's waves travel by.
    Shimmer {
        phase: f32,
        pace: f32,
        color: Color,
        tide: Option<u64>,
    },
    /// A finished tab not yet looked at; `step` counts the turns its
    /// stars take.
    Done {
        color: Color,
        step: u64,
    },
    /// `jolt` is which shake of the blocked rhythm this frame falls in,
    /// if any.
    Breathe {
        color: Color,
        jolt: Option<u64>,
    },
}

/// One window's per-frame chrome geometry.
struct Chrome {
    window: WindowId,
    tab_bar: Rect,
    /// Only the tabs in view; `more_left`/`more_right` mark hidden ones.
    tabs: Vec<TabBadge>,
    more_left: bool,
    more_right: bool,
    /// The scroll-mode label, with the match count once a search ran.
    scroll: Option<String>,
    rule: Rule,
    /// None when the bar is too narrow to hold it.
    controls: Option<Rect>,
    maximized: bool,
    hover: Option<Control>,
}

struct MinimizedTitle {
    id: WindowId,
    name: String,
    span: std::ops::Range<u16>,
}

static HOSTNAME: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned()
});

pub fn hostname() -> &'static str {
    &HOSTNAME
}

/// Status-line pointer to an agent tab that finished or got blocked unseen,
/// possibly in another session.
#[derive(Clone, PartialEq)]
pub struct Indicator {
    pub session: SessionId,
    pub window: WindowId,
    pub tab: usize,
    pub text: String,
}

struct StatusChrome {
    row: Rect,
    name: String,
    minimized: Vec<MinimizedTitle>,
    /// Where `›` marks titles that don't fit.
    more_titles: Option<u16>,
    host: String,
    clock: String,
    /// Left of the summary, when it fits.
    indicator: Option<(String, std::ops::Range<u16>)>,
    /// Per-state agent counts and the column they start at, left of the
    /// hostname.
    summary: Option<(Vec<(agent::Status, usize)>, u16)>,
}

enum PromptKind {
    Ex,
    Rename,
    Search,
}

struct Prompt {
    kind: PromptKind,
    textarea: TextArea<'static>,
}

impl Prompt {
    fn label(&self) -> &'static str {
        match self.kind {
            PromptKind::Ex => ":",
            PromptKind::Rename => "rename: ",
            PromptKind::Search => "/",
        }
    }

    fn text(&self) -> String {
        self.textarea.lines().first().cloned().unwrap_or_default()
    }
}

struct PromptChrome {
    /// The whole row, label included.
    line: Rect,
    label: &'static str,
    input: Rect,
    suggestions: Vec<&'static str>,
    suggestion_row: Option<Rect>,
}

struct HintChrome {
    rect: Rect,
    key_width: u16,
    /// `(keys, description)` per row.
    rows: Vec<(String, &'static str)>,
}

/// Everything the draw pass reads, recomputed each frame.
#[derive(Default)]
struct View {
    separators: Vec<Separator>,
    chrome: Vec<Chrome>,
    status: Option<StatusChrome>,
    message: Option<(Rect, String)>,
    prompt: Option<PromptChrome>,
    hints: Option<HintChrome>,
    /// Animation clock for this frame.
    elapsed: Duration,
}

pub struct Session {
    pub name: String,
    tree: Node,
    windows: HashMap<WindowId, Window>,
    focus: WindowId,
    /// The pending chord's keys, `Some` and empty right after the prefix.
    /// Only the resize repeat deadline expires it.
    chord: Option<Vec<KeyMatch>>,
    /// While armed, a bare direction key resizes again.
    resize_repeat: Option<Instant>,
    /// While armed, a bare `H`/`J`/`K`/`L` moves the tab again.
    move_repeat: Option<Instant>,
    /// While armed, a bare prefix press forwards again.
    send_prefix_repeat: Option<Instant>,
    /// View state only: the tree is untouched, focus leaving clears it, and
    /// it is never persisted.
    maximized: Option<WindowId>,
    /// Out of the layout tree but still running, in minimize order.
    minimized: Vec<WindowId>,
    hover: Option<(WindowId, Control)>,
    /// Index of the first tab shown in each overflowing tab bar.
    bar_start: HashMap<WindowId, usize>,
    prompt: Option<Prompt>,
    config: Arc<Config>,
    /// Shown on the bottom row until the next key press.
    message: Option<String>,
    selection: Option<Selection>,
    border_drag: Option<BorderDrag>,
    tab_drag: Option<TabDrag>,
    /// Set by the server each render pass.
    indicator: Option<Indicator>,
    /// Agent tab counts across every session, set by the server each
    /// render pass.
    summary: Vec<(agent::Status, usize)>,
    /// Tabs held as pending yanks, set by the server each render pass.
    yanked: Vec<TabId>,
    /// What the attached client's terminal answered about its colors, set
    /// by the server each render pass.
    term_colors: palette::TermColors,
    view: View,
    area: Rect,
    /// While rendering a preview, which keeps the bottom row to `area`.
    previewing: bool,
    /// The clock text as of the last computed view.
    clock: String,
    next_window_id: WindowId,
    force_redraw: bool,
    /// How the server wants the pet drawn over this session, if at all.
    pet: Option<pet::Image>,
    /// The cells left to the pet's image in the last frame drawn.
    pet_cells: Option<Rect>,
    /// Whether the last frame hid the pet for a transition or popover.
    pet_covered: bool,
    /// When the pet came back from being covered.
    pet_returned: Option<Instant>,
    /// The cell size in pixels of the server's client, if it draws images
    /// over the interface.
    graphics_cell: Option<(u16, u16)>,
    /// The rule images the last frame drawn left room for.
    rules: Vec<Graphic>,
    /// Whether any of them changed between the last two frames.
    rules_moving: bool,
    transitions: Transitions,
    tx: Sender<ServerEvent>,
    /// Where the session runs when it isn't on this server.
    pub host: Option<SessionHost>,
    /// Set by the server each render pass while the session's host is
    /// unreachable.
    offline: bool,
    /// Set by the server each render pass: the alias of a host whose
    /// snapshot is on its way.
    connecting: Option<String>,
}

/// A session on a connected host.
pub struct SessionHost {
    pub id: HostId,
    pub link: HostLink,
    pub remote: RemoteSessionId,
    /// The layout the host last heard of.
    pub synced: Option<LayoutSnap>,
}

impl Session {
    pub fn new(
        name: String,
        area: Rect,
        config: Arc<Config>,
        tx: Sender<ServerEvent>,
    ) -> anyhow::Result<Self> {
        let rect = tree_area(area);
        let tab = Tab::spawn(content_rect(rect), None, tx.clone())?;
        let first = Window::with_tab(0, rect, tab);
        let mut windows = HashMap::new();
        windows.insert(first.id, first);
        Ok(Self::assemble(
            name,
            Node::Leaf(0),
            windows,
            0,
            area,
            config,
            tx,
        ))
    }

    /// A session showing `windows` with nothing open over them.
    fn assemble(
        name: String,
        tree: Node,
        windows: HashMap<WindowId, Window>,
        focus: WindowId,
        area: Rect,
        config: Arc<Config>,
        tx: Sender<ServerEvent>,
    ) -> Self {
        let next_window_id = windows.keys().max().copied().unwrap_or(0) + 1;
        Self {
            name,
            tree,
            windows,
            focus,
            chord: None,
            resize_repeat: None,
            move_repeat: None,
            send_prefix_repeat: None,
            maximized: None,
            minimized: Vec::new(),
            hover: None,
            bar_start: HashMap::new(),
            prompt: None,
            config,
            message: None,
            selection: None,
            border_drag: None,
            tab_drag: None,
            indicator: None,
            summary: Vec::new(),
            yanked: Vec::new(),
            term_colors: palette::TermColors::default(),
            view: View::default(),
            area,
            previewing: false,
            clock: String::new(),
            next_window_id,
            force_redraw: true,
            pet: None,
            pet_cells: None,
            pet_covered: false,
            pet_returned: None,
            graphics_cell: None,
            rules: Vec::new(),
            rules_moving: false,
            transitions: Transitions::default(),
            tx,
            host: None,
            offline: false,
            connecting: None,
        }
    }

    /// Windows whose tabs all fail to spawn drop out of the tree. `None`
    /// when no window is left.
    pub fn restore(
        snap: &persist::SessionSnapshot,
        area: Rect,
        config: Arc<Config>,
        tx: Sender<ServerEvent>,
    ) -> Option<Self> {
        let mut tree = Some(persist::restore_node(&snap.tree));
        // Lay out first so PTYs spawn at their final size.
        let rects: HashMap<WindowId, Rect> = layout::compute(tree.as_ref()?, tree_area(area))
            .0
            .into_iter()
            .collect();
        let mut windows = HashMap::new();
        for wsnap in &snap.windows {
            let Some(&rect) = rects.get(&wsnap.id) else {
                // Not a leaf of the saved tree.
                continue;
            };
            if windows.contains_key(&wsnap.id) {
                continue;
            }
            match Window::restore(rect, wsnap, &tx) {
                Some(win) => {
                    windows.insert(wsnap.id, win);
                }
                None => tree = layout::remove_leaf(tree.take()?, wsnap.id),
            }
        }
        // Leaves with no snapshot drop out too.
        let mut tree = tree?;
        for id in layout::leaves(&tree) {
            if !windows.contains_key(&id) {
                tree = layout::remove_leaf(tree, id)?;
            }
        }
        let focus = layout::leaves(&tree).first().copied()?;
        Some(Self::assemble(
            snap.name.clone(),
            tree,
            windows,
            focus,
            area,
            config,
            tx,
        ))
    }

    /// Carries on a session the previous image handed off. `None` when no
    /// tab made it across.
    pub fn resume(
        state: upgrade::SessionState,
        config: Arc<Config>,
        tx: Sender<ServerEvent>,
    ) -> Option<Self> {
        let mut windows = HashMap::new();
        for wstate in state.windows {
            let tabs: Vec<Tab> = wstate
                .tabs
                .into_iter()
                .filter_map(|t| Tab::resume(t, tx.clone()).ok())
                .collect();
            if tabs.is_empty() {
                continue;
            }
            let active = wstate.active.min(tabs.len() - 1);
            windows.insert(
                wstate.id,
                Window {
                    id: wstate.id,
                    rect: upgrade::state_rect(wstate.rect),
                    tabs,
                    active,
                },
            );
        }
        let (tree, minimized, focus) =
            arrange(&state.tree, &state.minimized, state.focus, &windows)?;
        let mut session = Self::assemble(
            state.name,
            tree,
            windows,
            focus,
            upgrade::state_rect(state.area),
            config,
            tx,
        );
        session.minimized = minimized;
        Some(session)
    }

    /// Everything the next image needs to carry the session on.
    pub fn handoff(&mut self) -> upgrade::SessionState {
        let order = self.window_order();
        let windows = order
            .into_iter()
            .filter_map(|id| {
                let win = self.windows.get_mut(&id)?;
                Some(upgrade::WindowState {
                    id,
                    rect: upgrade::rect_state(win.rect),
                    active: win.active,
                    tabs: win.tabs.iter_mut().filter_map(Tab::handoff).collect(),
                })
            })
            .collect();
        upgrade::SessionState {
            name: self.name.clone(),
            area: upgrade::rect_state(self.area),
            tree: persist::capture_node(&self.tree),
            windows,
            minimized: self.minimized.clone(),
            focus: self.focus,
        }
    }

    /// Windows and tree leaves without a counterpart drop out. `None` when
    /// no window is left.
    pub fn from_remote(
        snap: SessionSnap,
        host: SessionHost,
        area: Rect,
        config: Arc<Config>,
        tx: Sender<ServerEvent>,
        now: Instant,
    ) -> Option<Self> {
        let mut windows = HashMap::new();
        for wsnap in snap.windows {
            let tabs: Vec<Tab> = wsnap
                .tabs
                .into_iter()
                .map(|t| Tab::from_remote(host.link.clone(), t, now))
                .collect();
            if tabs.is_empty() {
                continue;
            }
            let active = wsnap.active.min(tabs.len() - 1);
            windows.insert(
                wsnap.id,
                Window {
                    id: wsnap.id,
                    rect: Rect::default(),
                    tabs,
                    active,
                },
            );
        }
        let (tree, minimized, focus) = arrange(&snap.tree, &snap.minimized, snap.focus, &windows)?;
        let mut session = Self::assemble(snap.name, tree, windows, focus, area, config, tx);
        session.minimized = minimized;
        session.host = Some(host);
        Some(session)
    }

    pub fn is_remote(&self) -> bool {
        self.host.is_some()
    }

    /// The whole session for an adopting hub, plus each tab's sync
    /// baseline.
    pub fn remote_snapshot(
        &mut self,
        id: RemoteSessionId,
        now: Instant,
    ) -> (SessionSnap, Vec<(TabId, Synced)>) {
        let mut synced = Vec::new();
        let mut windows = Vec::new();
        for id in self.window_order() {
            let Some(win) = self.windows.get_mut(&id) else {
                continue;
            };
            let tabs = win
                .tabs
                .iter_mut()
                .map(|tab| {
                    let (snap, base) = tab.wire_snapshot(now);
                    synced.push((tab.id, base));
                    snap
                })
                .collect();
            windows.push(WindowSnap {
                id,
                active: win.active,
                tabs,
            });
        }
        let snap = SessionSnap {
            id,
            name: self.name.clone(),
            tree: persist::capture_node(&self.tree),
            windows,
            minimized: self.minimized.clone(),
            focus: self.focus,
        };
        (snap, synced)
    }

    /// The layout as its host knows it. `None` while any tab has no
    /// address on the host.
    pub fn layout_snap(&self) -> Option<LayoutSnap> {
        let mut windows = Vec::new();
        for id in self.window_order() {
            let win = self.windows.get(&id)?;
            let tabs = win.tabs.iter().map(Tab::wire).collect::<Option<_>>()?;
            windows.push(WindowLayout {
                id,
                active: win.active,
                tabs,
            });
        }
        Some(LayoutSnap {
            tree: persist::capture_node(&self.tree),
            windows,
            minimized: self.minimized.clone(),
            focus: self.focus,
        })
    }

    /// Rebuilds the windows from a hub's layout. `pool` holds tabs the
    /// layout moved here from other sessions. Tabs of this session the
    /// layout leaves out stay alive in the focused window. Returns whether
    /// any tab is left.
    pub fn relayout(
        &mut self,
        layout: &LayoutSnap,
        resolve: impl Fn(TabRef) -> Option<TabId>,
        mut pool: HashMap<TabId, Tab>,
    ) -> bool {
        let mut own = Vec::new();
        let mut rects = HashMap::new();
        for (id, win) in self.windows.drain() {
            rects.insert(id, win.rect);
            for tab in win.tabs {
                own.push(tab.id);
                pool.insert(tab.id, tab);
            }
        }
        for wl in &layout.windows {
            let tabs: Vec<Tab> = wl
                .tabs
                .iter()
                .filter_map(|&r| pool.remove(&resolve(r)?))
                .collect();
            if tabs.is_empty() {
                continue;
            }
            let active = wl.active.min(tabs.len() - 1);
            let rect = rects.get(&wl.id).copied().unwrap_or_default();
            self.windows.insert(
                wl.id,
                Window {
                    id: wl.id,
                    rect,
                    tabs,
                    active,
                },
            );
        }
        let left: Vec<Tab> = own.iter().filter_map(|id| pool.remove(id)).collect();
        let arranged = arrange(&layout.tree, &layout.minimized, layout.focus, &self.windows);
        match arranged {
            Some((tree, minimized, focus)) => {
                self.tree = tree;
                self.minimized = minimized;
                self.focus = focus;
            }
            None => {
                let Some(first) = left.first() else {
                    return false;
                };
                let id = self.windows.keys().max().map_or(0, |id| id + 1);
                let rect = first.rect;
                self.windows.insert(
                    id,
                    Window {
                        id,
                        rect,
                        tabs: Vec::new(),
                        active: 0,
                    },
                );
                self.tree = Node::Leaf(id);
                self.minimized.clear();
                self.focus = id;
            }
        }
        if let Some(win) = self.windows.get_mut(&self.focus) {
            win.tabs.extend(left);
        }
        self.next_window_id = self.windows.keys().max().copied().unwrap_or(0) + 1;
        self.maximized = None;
        self.selection = None;
        self.force_redraw = true;
        true
    }

    pub fn snapshot(&mut self) -> persist::SessionSnapshot {
        self.refresh_claude_sessions();
        let windows = layout::leaves(&self.tree)
            .into_iter()
            .filter_map(|id| {
                let win = self.windows.get(&id)?;
                let tabs = win
                    .tabs
                    .iter()
                    .map(|tab| {
                        let cwd = tab.working_dir().unwrap_or_else(|| {
                            // No readable cwd. Home beats losing the tab.
                            std::env::var_os("HOME")
                                .map(std::path::PathBuf::from)
                                .unwrap_or_else(|| "/".into())
                        });
                        persist::TabSnapshot {
                            cwd,
                            claude_session: tab.claude_session.clone(),
                            name: tab.is_manually_named().then(|| tab.name.clone()),
                        }
                    })
                    .collect();
                Some(persist::WindowSnapshot {
                    id,
                    active: win.active,
                    tabs,
                })
            })
            .collect();
        persist::SessionSnapshot {
            name: self.name.clone(),
            tree: persist::capture_node(&self.tree),
            windows,
        }
    }

    /// Re-read per save so the id tracks the live session across `/clear`.
    /// A tab with no readable session file keeps the id it has.
    fn refresh_claude_sessions(&mut self) {
        for win in self.windows.values_mut() {
            for tab in win.tabs.iter_mut() {
                if !tab.running_claude {
                    continue;
                }
                if let Some(id) = tab.claude_session_id() {
                    tab.claude_session = Some(id);
                }
            }
        }
    }

    pub fn has_tab(&self, id: TabId) -> bool {
        self.windows
            .values()
            .any(|w| w.tabs.iter().any(|t| t.id == id))
    }

    pub fn locate_tab(&self, id: TabId) -> Option<(WindowId, usize)> {
        self.windows
            .iter()
            .find_map(|(&wid, w)| w.tabs.iter().position(|t| t.id == id).map(|i| (wid, i)))
    }

    /// Feed PTY output to the tab and re-run name and agent detection.
    pub fn pty_output(&mut self, id: TabId, bytes: &[u8]) -> Option<Notice> {
        let osc_titles = self.config.osc_titles;
        let win = self
            .windows
            .values_mut()
            .find(|w| w.tabs.iter().any(|t| t.id == id))?;
        let background = win.active_tab().id != id;
        let tab = win.find_tab_mut(id)?;
        tab.advance(bytes);
        tab.note_output(bytes.len(), Instant::now());
        let (mut changed, notice) = tab.refresh_identity(osc_titles);
        let rang = tab.take_bell();
        tab.note_unsent(bytes.len(), rang);
        changed |= background && mark_activity(tab, rang);
        if changed {
            self.force_redraw = true;
        }
        notice
    }

    /// Mirrors a host's update, with the same activity marks as local
    /// output.
    pub fn remote_update(&mut self, id: TabId, update: TabUpdate, now: Instant) {
        let Some(win) = self
            .windows
            .values_mut()
            .find(|w| w.tabs.iter().any(|t| t.id == id))
        else {
            return;
        };
        let background = win.active_tab().id != id;
        let Some(tab) = win.find_tab_mut(id) else {
            return;
        };
        let change = tab.apply_remote(update, now);
        let marked =
            background && (change.output || change.bell) && mark_activity(tab, change.bell);
        if change.display || marked {
            self.force_redraw = true;
        }
    }

    pub fn find_tab_mut(&mut self, id: TabId) -> Option<&mut Tab> {
        self.windows.values_mut().find_map(|w| w.find_tab_mut(id))
    }

    pub fn tabs(&self) -> impl Iterator<Item = &Tab> {
        self.windows.values().flat_map(|w| w.tabs.iter())
    }

    pub fn tabs_mut(&mut self) -> impl Iterator<Item = &mut Tab> {
        self.windows.values_mut().flat_map(|w| w.tabs.iter_mut())
    }

    /// Joins the focused window at its own size, for a hub's layout to
    /// place.
    pub fn adopt_tab(&mut self, tab: Tab) {
        if let Some(win) = self.windows.get_mut(&self.focus) {
            win.tabs.push(tab);
        }
    }

    pub fn has_pending_idle(&self) -> bool {
        self.windows
            .values()
            .any(|w| w.tabs.iter().any(|t| t.agent_pending_idle()))
    }

    pub fn has_pending_repeat(&self) -> bool {
        self.resize_repeat.is_some()
            || self.move_repeat.is_some()
            || self.send_prefix_repeat.is_some()
    }

    /// Close any repeat window whose deadline passed.
    pub fn tick_repeats(&mut self, now: Instant) {
        if self.resize_repeat.is_some_and(|deadline| now >= deadline) {
            self.resize_repeat = None;
            self.chord = None;
            self.force_redraw = true;
        }
        if self.move_repeat.is_some_and(|deadline| now >= deadline) {
            self.move_repeat = None;
        }
        if self
            .send_prefix_repeat
            .is_some_and(|deadline| now >= deadline)
        {
            self.send_prefix_repeat = None;
        }
    }

    /// Commit idle debounces that elapsed without more output.
    pub fn tick_agents(&mut self, now: std::time::Instant) -> Vec<Notice> {
        let mut notices = Vec::new();
        for win in self.windows.values_mut() {
            for tab in &mut win.tabs {
                let (changed, notice) = tab.tick_agent(now);
                if changed {
                    self.force_redraw = true;
                }
                notices.extend(notice);
            }
        }
        notices
    }

    /// Tabs resize on the next compute pass.
    pub fn set_area(&mut self, area: Rect) {
        self.area = area;
        self.force_redraw = true;
    }

    pub fn request_redraw(&mut self) {
        self.force_redraw = true;
    }

    pub fn materialize(&mut self) {
        self.transitions.materialize(
            self.config.attach_style,
            self.config.palette,
            self.term_colors,
        );
    }

    pub fn set_config(&mut self, config: Arc<Config>) {
        self.config = config;
        self.force_redraw = true;
    }

    pub fn show_message(&mut self, text: String) {
        self.message = Some(text);
        self.force_redraw = true;
    }

    pub fn window_count(&self) -> usize {
        self.windows.len()
    }

    /// In layout order, then tab order.
    pub fn agent_tabs(&self) -> Vec<(WindowId, usize)> {
        let mut out = Vec::new();
        for id in layout::leaves(&self.tree) {
            let Some(win) = self.windows.get(&id) else {
                continue;
            };
            for (i, tab) in win.tabs.iter().enumerate() {
                if tab.agent.is_some() {
                    out.push((id, i));
                }
            }
        }
        out
    }

    /// The most pressing agent state across on-screen tabs.
    pub fn urgency(&self) -> Option<agent::Urgency> {
        self.agent_tabs()
            .into_iter()
            .filter_map(|(id, i)| self.tab_at(id, i)?.agent.as_ref()?.urgency())
            .max()
    }

    /// On-screen windows in layout order, then minimized ones.
    pub fn window_order(&self) -> Vec<WindowId> {
        let mut ids = layout::leaves(&self.tree);
        ids.extend(self.minimized.iter().copied());
        ids
    }

    /// Done or blocked agent tabs, in window order.
    pub fn attention_tabs(&self) -> Vec<(WindowId, usize)> {
        let mut out = Vec::new();
        for id in self.window_order() {
            let Some(win) = self.windows.get(&id) else {
                continue;
            };
            for (i, tab) in win.tabs.iter().enumerate() {
                if tab.agent.as_ref().is_some_and(|t| t.needs_attention()) {
                    out.push((id, i));
                }
            }
        }
        out
    }

    pub fn focused_active(&self) -> (WindowId, usize) {
        let active = self.windows.get(&self.focus).map_or(0, |w| w.active);
        (self.focus, active)
    }

    pub fn set_terminal_colors(&mut self, colors: palette::TermColors) {
        if self.term_colors != colors {
            self.term_colors = colors;
            self.force_redraw = true;
        }
    }

    pub fn set_indicator(&mut self, indicator: Option<Indicator>) {
        if self.indicator != indicator {
            self.indicator = indicator;
            self.force_redraw = true;
        }
    }

    pub fn set_pet(&mut self, pet: Option<pet::Image>) {
        if self.pet != pet {
            self.pet = pet;
            self.force_redraw = true;
        }
    }

    pub fn set_graphics(&mut self, cell: Option<(u16, u16)>) {
        if self.graphics_cell != cell {
            self.graphics_cell = cell;
            self.force_redraw = true;
        }
    }

    /// The rule images the last frame drawn left room for.
    pub fn rules(&self) -> &[Graphic] {
        &self.rules
    }

    /// Whether a comet is on the move or a jolt under way, which wants a
    /// frame's pace.
    pub fn rules_moving(&self) -> bool {
        self.rules_moving
    }

    /// Where the last frame drawn left room for the pet's image.
    pub fn pet_cells(&self) -> Option<Rect> {
        self.pet_cells
    }

    /// How far the pet has faded in since returning, from 0 to 1.
    pub fn pet_fade(&self, now: Instant) -> f32 {
        self.pet_returned.map_or(1.0, |at| {
            (now.duration_since(at).as_secs_f32() / pet::FADE.as_secs_f32()).min(1.0)
        })
    }

    pub fn set_summary(&mut self, summary: Vec<(agent::Status, usize)>) {
        if self.summary != summary {
            self.summary = summary;
            self.force_redraw = true;
        }
    }

    /// Each agent tab's status, idle ones included.
    pub fn agent_statuses(&self, now: Instant) -> impl Iterator<Item = agent::Status> + '_ {
        self.windows
            .values()
            .flat_map(|win| &win.tabs)
            .filter_map(move |tab| tab.agent.as_ref().map(|a| a.visual(now).status))
    }

    pub fn set_yanked(&mut self, yanked: Vec<TabId>) {
        if self.yanked != yanked {
            self.yanked = yanked;
            self.force_redraw = true;
        }
    }

    pub fn set_offline(&mut self, offline: bool) {
        if self.offline != offline {
            self.offline = offline;
            self.force_redraw = true;
        }
    }

    pub fn is_offline(&self) -> bool {
        self.offline
    }

    pub fn set_connecting(&mut self, alias: Option<String>) {
        if self.connecting != alias {
            self.connecting = alias;
            self.force_redraw = true;
        }
    }

    /// In layout order, then tab order.
    pub fn all_tabs(&self) -> Vec<(WindowId, usize)> {
        let mut out = Vec::new();
        for id in layout::leaves(&self.tree) {
            let Some(win) = self.windows.get(&id) else {
                continue;
            };
            out.extend((0..win.tabs.len()).map(|i| (id, i)));
        }
        out
    }

    pub fn tab_at(&self, window: WindowId, index: usize) -> Option<&Tab> {
        self.windows.get(&window)?.tabs.get(index)
    }

    pub fn tab_at_mut(&mut self, window: WindowId, index: usize) -> Option<&mut Tab> {
        self.windows.get_mut(&window)?.tabs.get_mut(index)
    }

    pub fn key_to_tab(&mut self, window: WindowId, index: usize, key: KeyEvent) {
        if let Some((code, mods)) = map_key(key)
            && let Some(win) = self.windows.get_mut(&window)
            && let Some(tab) = win.tabs.get_mut(index)
        {
            // Typing into a scrolled-back tab would otherwise go unseen.
            tab.exit_scroll_mode();
            tab.key_down(code, mods);
        }
    }

    /// A wheel tick over a tab drawn at `content`, outside its window.
    pub fn wheel_to_tab(
        &mut self,
        window: WindowId,
        index: usize,
        mouse: &CtMouseEvent,
        content: Rect,
    ) {
        if let Some(tab) = self.tab_at_mut(window, index) {
            wheel(tab, mouse, content);
        }
    }

    pub fn paste_to_tab(&mut self, window: WindowId, index: usize, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(win) = self.windows.get_mut(&window)
            && let Some(tab) = win.tabs.get_mut(index)
        {
            tab.send_paste(text);
        }
    }

    pub fn goto_tab(&mut self, window: WindowId, index: usize) {
        if self.minimized.contains(&window) {
            self.restore_window(window);
            if self.minimized.contains(&window) {
                return;
            }
            self.focus_tab(window, index);
            self.set_maximized(Some(window));
            return;
        }
        self.focus_tab(window, index);
    }

    pub fn focus_tab(&mut self, window: WindowId, index: usize) {
        let Some(win) = self.windows.get_mut(&window) else {
            return;
        };
        if index < win.tabs.len() && win.active != index {
            win.active = index;
            self.drop_selection_in(window);
        }
        self.set_focus(window);
        self.force_redraw = true;
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Option<Effect> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if self.message.take().is_some() {
            self.force_redraw = true;
        }
        if self.prompt.is_some() {
            return self.handle_prompt_key(key);
        }
        // A key racing the timer must not land in a repeat window that
        // already expired.
        self.tick_repeats(Instant::now());
        if let Some(mut path) = self.chord.take() {
            // Re-armed below if this key resizes again.
            self.resize_repeat = None;
            // The hint popup changes or closes either way.
            self.force_redraw = true;
            // Escape right after the prefix also clears the pending yank.
            if key.code == CtKeyCode::Esc {
                return path.is_empty().then_some(Effect::ClearYank);
            }
            let node = self
                .config
                .keys
                .node_at(&path)
                .expect("pending chord path resolves to a node");
            match node.get(KeyMatch::from_event(key)) {
                // A resize keeps the submap open so a bare direction key
                // resizes again.
                Some(&KeyTrie::Command(command)) => {
                    if matches!(command, Command::ResizeDir(_)) {
                        self.chord = Some(path);
                        self.resize_repeat = Some(Instant::now() + RESIZE_REPEAT);
                    }
                    return self.execute(command);
                }
                Some(KeyTrie::Node(_)) => {
                    path.push(KeyMatch::from_event(key));
                    self.chord = Some(path);
                }
                // An unbound key ends the chord and goes nowhere.
                None => {}
            }
            return None;
        }
        // Any other key closes the move-repeat window and goes nowhere.
        if self.move_repeat.take().is_some() {
            if let Some(dir) = move_repeat_dir(key) {
                return self.execute(Command::MoveTabDir(dir));
            }
            return None;
        }
        if self.send_prefix_repeat.take().is_some() && self.config.keys.is_prefix(key) {
            return self.execute(Command::SendPrefix);
        }
        if self.config.keys.is_prefix(key) {
            self.chord = Some(Vec::new());
            self.force_redraw = true;
            return None;
        }
        // Scroll mode swallows every key.
        if let Some(win) = self.windows.get_mut(&self.focus)
            && win.active_tab().scroll_mode()
        {
            let page = win.content_rect().height.max(1) as isize;
            let tab = win.active_tab_mut();
            match key.code {
                CtKeyCode::Char('k') | CtKeyCode::Up => {
                    tab.scroll_by(-1);
                }
                CtKeyCode::Char('j') | CtKeyCode::Down => {
                    tab.scroll_by(1);
                }
                CtKeyCode::PageUp => {
                    tab.scroll_by(-page);
                }
                CtKeyCode::PageDown => {
                    tab.scroll_by(page);
                }
                CtKeyCode::Esc | CtKeyCode::Char('q') => tab.exit_scroll_mode(),
                CtKeyCode::Char('n') => {
                    tab.jump_to_match(true);
                }
                CtKeyCode::Char('N') => {
                    tab.jump_to_match(false);
                }
                CtKeyCode::Char('/') => self.open_prompt(PromptKind::Search, String::new()),
                _ => {}
            }
            self.force_redraw = true;
            return None;
        }
        // A write fails once the child exits. The exit event follows.
        if let Some((code, mods)) = map_key(key)
            && let Some(win) = self.windows.get_mut(&self.focus)
        {
            win.active_tab_mut().key_down(code, mods);
        }
        None
    }

    fn write_prefix_key(&mut self) {
        let prefix = self.config.keys.prefix;
        let mut mods = CtMods::NONE;
        if prefix.ctrl {
            mods |= CtMods::CONTROL;
        }
        if prefix.shift {
            mods |= CtMods::SHIFT;
        }
        if let Some((code, mods)) = map_key(KeyEvent::new(prefix.code, mods))
            && let Some(win) = self.windows.get_mut(&self.focus)
        {
            win.active_tab_mut().key_down(code, mods);
        }
    }

    /// Both terminal and right-click pastes come through here.
    pub fn paste_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(prompt) = self.prompt.as_mut() {
            prompt.textarea.insert_str(input::prompt_paste(text));
            self.force_redraw = true;
            return;
        }
        if let Some(win) = self.windows.get_mut(&self.focus) {
            win.active_tab_mut().send_paste(text);
        }
    }

    pub fn handle_mouse(&mut self, mouse: CtMouseEvent) -> Option<Effect> {
        let pos = Position::new(mouse.column, mouse.row);
        // Shift bypasses a program's mouse grab.
        let shift = mouse.modifiers.contains(CtMods::SHIFT);
        if self.border_drag.is_some() {
            return self.drag_border(&mouse, pos);
        }
        // A press means the drag's release went missing.
        if matches!(mouse.kind, CtMouseKind::Down(_)) && self.tab_drag.take().is_some() {
            self.force_redraw = true;
        }
        if self.tab_drag.is_some() {
            return self.drag_tab(&mouse, pos);
        }
        match mouse.kind {
            CtMouseKind::Down(button) => {
                if button == CtMouseButton::Left
                    && let Some(id) = self.minimized_title_at(pos)
                {
                    self.restore_window(id);
                    return None;
                }
                if button == CtMouseButton::Left
                    && let Some(indicator) = self.indicator_at(pos)
                {
                    return Some(Effect::GotoIndicator(indicator));
                }
                // Badges win over a tab bar's drag boundary.
                if button == CtMouseButton::Left
                    && let Some(id) = self.window_at(pos)
                    && let Some(index) = self.tab_badge_at(id, pos)
                {
                    if self.focus != id {
                        self.set_focus(id);
                        self.force_redraw = true;
                    }
                    let chrome = self.view.chrome.iter().find(|c| c.window == id)?;
                    self.tab_drag = Some(TabDrag {
                        window: id,
                        index,
                        bar: chrome.tab_bar.y,
                        spans: chrome
                            .tabs
                            .iter()
                            .map(|b| (b.index, b.span.clone()))
                            .collect(),
                        grab: pos.x,
                        moved: false,
                        target: None,
                    });
                    return None;
                }
                // A press on a boundary starts a drag. A click on the chrome
                // underneath resolves on release if nothing moved.
                if button == CtMouseButton::Left
                    && self.maximized.is_none()
                    && let Some((path, _)) =
                        layout::boundary_at(&self.tree, tree_area(self.area), pos)
                {
                    self.border_drag = Some(BorderDrag { path, moved: false });
                    return None;
                }
                let id = self.window_at(pos)?;
                if self.focus != id {
                    self.set_focus(id);
                    self.force_redraw = true;
                }
                if button == CtMouseButton::Left
                    && let Some(control) = self.control_at(id, pos)
                {
                    self.click_control(id, control);
                    return None;
                }
                if button == CtMouseButton::Middle
                    && let Some(index) = self.tab_badge_at(id, pos)
                {
                    if let Some(tab) = self.tab_at_mut(id, index) {
                        tab.kill();
                    }
                    return None;
                }
                let win = self.windows.get_mut(&id).expect("window exists");
                let content = win.content_rect();
                let tab = win.active_tab_mut();
                if tab.mouse_grabbed() && !shift {
                    forward_mouse(tab, &mouse, content);
                    return None;
                }
                match button {
                    CtMouseButton::Left if content.contains(pos) => {
                        let cell = clamp_to_content(pos, content);
                        self.selection = Some(Selection {
                            window: id,
                            start: cell,
                            end: cell,
                            dragging: true,
                        });
                        self.force_redraw = true;
                    }
                    CtMouseButton::Right => {
                        return if self.selection.is_some() {
                            self.yank_selection()
                        } else {
                            Some(Effect::Paste)
                        };
                    }
                    _ => {}
                }
            }
            CtMouseKind::Drag(CtMouseButton::Left) if self.selection.is_some() => {
                let sel = self.selection.as_mut().expect("checked above");
                let win = self.windows.get(&sel.window)?;
                sel.end = clamp_to_content(pos, win.content_rect());
                self.force_redraw = true;
            }
            CtMouseKind::Up(_) | CtMouseKind::Drag(_) | CtMouseKind::Moved => {
                // A click without motion selects nothing.
                if matches!(mouse.kind, CtMouseKind::Up(CtMouseButton::Left))
                    && self.selection.as_ref().is_some_and(|s| s.start == s.end)
                {
                    self.selection = None;
                    self.force_redraw = true;
                }
                if let Some(id) = self.window_at(pos) {
                    let win = self.windows.get_mut(&id).expect("window exists");
                    let content = win.content_rect();
                    let tab = win.active_tab_mut();
                    if tab.mouse_grabbed() && !shift {
                        forward_mouse(tab, &mouse, content);
                    }
                }
                // Copy-on-select yanks on release but keeps the highlight.
                if matches!(mouse.kind, CtMouseKind::Up(CtMouseButton::Left))
                    && let Some(sel) = self.selection.as_mut()
                    && sel.dragging
                {
                    sel.dragging = false;
                    if self.config.copy_on_select
                        && let Some(text) = self.selection_text()
                    {
                        self.message = Some(format!(
                            "copied {}",
                            count(text.chars().count(), "character")
                        ));
                        self.force_redraw = true;
                        return Some(Effect::Copy(text));
                    }
                }
                if mouse.kind == CtMouseKind::Moved {
                    let hover = self
                        .window_at(pos)
                        .and_then(|id| self.control_at(id, pos).map(|c| (id, c)));
                    if hover != self.hover {
                        self.hover = hover;
                        self.force_redraw = true;
                    }
                    return Some(Effect::Pointer(self.pointer_shape(pos)));
                }
            }
            CtMouseKind::ScrollUp | CtMouseKind::ScrollDown => {
                let id = self.window_at(pos)?;
                let win = self.windows.get_mut(&id).expect("window exists");
                let bar = win.tab_bar_rect();
                if bar.height > 0 && pos.y == bar.y {
                    let index = if mouse.kind == CtMouseKind::ScrollUp {
                        win.active.saturating_sub(1)
                    } else {
                        win.active + 1
                    };
                    self.set_focus(id);
                    self.select_tab(index);
                    self.force_redraw = true;
                    return None;
                }
                let content = win.content_rect();
                if !wheel(win.active_tab_mut(), &mouse, content) {
                    return None;
                }
                self.set_focus(id);
                self.force_redraw = true;
            }
            _ => {}
        }
        None
    }

    /// A release without motion is a plain click on the chrome underneath.
    fn drag_border(&mut self, mouse: &CtMouseEvent, pos: Position) -> Option<Effect> {
        let drag = self.border_drag.as_mut().expect("drag in progress");
        match mouse.kind {
            CtMouseKind::Drag(CtMouseButton::Left) => {
                drag.moved = true;
                let path = drag.path.clone();
                if layout::drag_boundary(
                    &mut self.tree,
                    tree_area(self.area),
                    &path,
                    pos,
                    (MIN_COLS, MIN_ROWS),
                ) {
                    self.force_redraw = true;
                }
            }
            CtMouseKind::Up(CtMouseButton::Left) => {
                let moved = drag.moved;
                self.border_drag = None;
                if !moved && let Some(id) = self.window_at(pos) {
                    if self.focus != id {
                        self.set_focus(id);
                        self.force_redraw = true;
                    }
                    if let Some(control) = self.control_at(id, pos) {
                        self.click_control(id, control);
                    }
                }
            }
            _ => {}
        }
        None
    }

    /// A release without leaving the badge is a plain click.
    fn drag_tab(&mut self, mouse: &CtMouseEvent, pos: Position) -> Option<Effect> {
        let drag = self.tab_drag.as_ref().expect("drag in progress");
        let (id, index) = (drag.window, drag.index);
        match mouse.kind {
            CtMouseKind::Drag(CtMouseButton::Left) => {
                let drag = self.tab_drag.as_mut().expect("drag in progress");
                let moved = drag.moved || drag.badge_at(pos) != Some(index);
                let target = drag.drop_target(pos);
                if drag.moved != moved || drag.target != target {
                    drag.moved = moved;
                    drag.target = target;
                    self.force_redraw = true;
                }
                if moved {
                    return Some(Effect::Pointer("grabbing"));
                }
            }
            CtMouseKind::Up(CtMouseButton::Left) => {
                let drag = self.tab_drag.take().expect("drag in progress");
                if !drag.moved {
                    self.select_tab(index);
                } else if let Some(target) = drag.drop_target(pos) {
                    self.move_tab_within(id, index, target);
                }
                self.force_redraw = true;
                return Some(Effect::Pointer(self.pointer_shape(pos)));
            }
            _ => {}
        }
        None
    }

    /// The active tab stays active wherever it lands.
    fn move_tab_within(&mut self, id: WindowId, from: usize, to: usize) {
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        if from >= win.tabs.len() || to >= win.tabs.len() {
            return;
        }
        let tab = win.tabs.remove(from);
        win.tabs.insert(to, tab);
        win.active = moved_index(win.active, from, to);
        self.force_redraw = true;
    }

    /// An OSC 22 pointer name. Terminals without pointer support ignore it.
    fn pointer_shape(&self, pos: Position) -> &'static str {
        // Controls and badges win over a tab bar's drag boundary.
        if self.window_at(pos).is_some_and(|id| {
            self.control_at(id, pos).is_some() || self.tab_badge_at(id, pos).is_some()
        }) {
            return "pointer";
        }
        if self.minimized_title_at(pos).is_some() || self.indicator_at(pos).is_some() {
            return "pointer";
        }
        if self.maximized.is_some() {
            return "default";
        }
        match layout::boundary_at(&self.tree, tree_area(self.area), pos) {
            Some((_, SplitKind::SideBySide)) => "ew-resize",
            Some((_, SplitKind::Stacked)) => "ns-resize",
            None => "default",
        }
    }

    fn window_at(&self, pos: Position) -> Option<WindowId> {
        // Only the maximized window is on screen. The rest keep stale rects.
        if let Some(id) = self.maximized {
            return self
                .windows
                .get(&id)
                .filter(|w| w.rect.contains(pos))
                .map(|w| w.id);
        }
        self.windows
            .values()
            // Minimized windows keep stale rects too.
            .find(|w| w.rect.contains(pos) && !self.minimized.contains(&w.id))
            .map(|w| w.id)
    }

    fn yank_selection(&mut self) -> Option<Effect> {
        let text = self.selection_text();
        self.selection = None;
        self.force_redraw = true;
        text.map(Effect::Copy)
    }

    fn selection_text(&self) -> Option<String> {
        let sel = self.selection.as_ref()?;
        let win = self.windows.get(&sel.window)?;
        let tab = win.active_tab();
        let ((c0, r0), (c1, r1)) = sel.normalized();
        let screen = tab.engine.screen();
        let lines = screen.lines_in_phys_range(tab.view_range());
        let mut rows: Vec<String> = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            let row = i as u16;
            if row < r0 || row > r1 {
                continue;
            }
            let (from, to) = selection_span(row, (c0, r0), (c1, r1));
            let mut text = String::new();
            for cell in line.visible_cells() {
                let x = cell.cell_index() as u16;
                if x >= from && x <= to {
                    text.push_str(cell.str());
                }
            }
            rows.push(text.trim_end().to_string());
        }
        let text = rows.join("\n");
        (!text.is_empty()).then_some(text)
    }

    #[cfg(test)]
    pub fn run(&mut self, command: Command) -> Option<Effect> {
        self.execute(command)
    }

    fn execute(&mut self, command: Command) -> Option<Effect> {
        match command {
            Command::SplitSideBySide => self.split(SplitKind::SideBySide),
            Command::SplitStacked => self.split(SplitKind::Stacked),
            Command::NewTab => self.new_tab(),
            Command::NextTab => self.cycle_tab(1),
            Command::PrevTab => self.cycle_tab(-1),
            Command::SelectTab(index) => self.select_tab(index),
            Command::OnlyWindow => self.only_window(),
            Command::FocusDir(dir) => self.focus_dir(dir),
            Command::ResizeDir(dir) => self.resize_focused(dir),
            Command::Rebalance => {
                layout::rebalance(&mut self.tree);
                self.force_redraw = true;
            }
            Command::MoveTabDir(dir) => {
                if self.move_tab_dir(dir) {
                    self.move_repeat = Some(Instant::now() + MOVE_REPEAT);
                }
            }
            Command::SwapDir(dir) => self.swap_dir(dir),
            Command::Maximize => self.toggle_maximize(self.focus),
            Command::MinimizeWindow => self.minimize_window(self.focus),
            Command::RestoreWindow => self.restore_last_minimized(),
            Command::Rotate => {
                if layout::rotate(&mut self.tree, self.focus) {
                    self.force_redraw = true;
                }
            }
            Command::Detach => return Some(Effect::Detach),
            Command::CycleAgent => return Some(Effect::CycleAgent),
            Command::Switcher => return Some(Effect::OpenSwitcher),
            Command::Grid => return Some(Effect::OpenGrid),
            Command::FindTab => return Some(Effect::OpenFinder),
            Command::OpenEx => self.open_prompt(PromptKind::Ex, String::new()),
            Command::RenameTab => {
                let name = self.windows[&self.focus].active_tab().name.clone();
                self.open_prompt(PromptKind::Rename, name);
            }
            // The exit event removes the tab.
            Command::CloseTab => {
                if let Some(win) = self.windows.get_mut(&self.focus) {
                    win.active_tab_mut().kill();
                }
            }
            Command::CloseWindow => self.close_window(),
            Command::YankTab => {
                let id = self.windows[&self.focus].active_tab().id;
                return Some(Effect::YankTab(id));
            }
            Command::PasteTab => return Some(Effect::PasteTab),
            Command::YankOutput => return self.yank_last_output(),
            Command::SendPrefix => {
                self.write_prefix_key();
                self.send_prefix_repeat = Some(Instant::now() + SEND_PREFIX_REPEAT);
            }
            Command::ScrollMode => {
                if let Some(win) = self.windows.get_mut(&self.focus) {
                    win.active_tab_mut().enter_scroll_mode();
                    self.force_redraw = true;
                }
            }
            Command::Search => {
                if let Some(win) = self.windows.get_mut(&self.focus) {
                    win.active_tab_mut().enter_scroll_mode();
                    self.open_prompt(PromptKind::Search, String::new());
                }
            }
        }
        None
    }

    fn yank_last_output(&mut self) -> Option<Effect> {
        let win = self.windows.get_mut(&self.focus)?;
        let output = win.active_tab_mut().last_command_output();
        self.force_redraw = true;
        let text = match output {
            LastOutput::Text(text) if text.is_empty() => {
                self.message = Some("last command produced no output".into());
                return None;
            }
            LastOutput::Text(text) => text,
            LastOutput::NoneCompleted => {
                self.message = Some("no completed command output".into());
                return None;
            }
            LastOutput::NoBoundaries => {
                self.message = Some("shell reports no command boundaries".into());
                return None;
            }
        };
        self.message = Some(format!(
            "copied {}",
            count(text.chars().count(), "character")
        ));
        Some(Effect::Copy(text))
    }

    fn open_prompt(&mut self, kind: PromptKind, text: String) {
        let mut textarea = TextArea::from([text]);
        textarea.move_cursor(ratatui_textarea::CursorMove::End);
        // The default cursor-line underline looks like stray chrome here.
        textarea.set_cursor_line_style(Style::default());
        self.prompt = Some(Prompt { kind, textarea });
        self.force_redraw = true;
    }

    fn handle_prompt_key(&mut self, key: KeyEvent) -> Option<Effect> {
        self.force_redraw = true;
        match key.code {
            CtKeyCode::Esc => {
                self.prompt = None;
            }
            CtKeyCode::Enter => {
                let prompt = self.prompt.take().expect("prompt is open");
                let text = prompt.text();
                match prompt.kind {
                    PromptKind::Ex => match ex::parse(&text) {
                        Some(ExCommand::SplitSideBySide) => self.split(SplitKind::SideBySide),
                        Some(ExCommand::SplitStacked) => self.split(SplitKind::Stacked),
                        Some(ExCommand::Write(path)) => self.write_tab_content(&path),
                        Some(ExCommand::NewSession(name)) => {
                            return Some(Effect::NewSession(name));
                        }
                        Some(ExCommand::RenameSession(name)) => {
                            return Some(Effect::RenameSession(name));
                        }
                        Some(ExCommand::KillSession(name)) => {
                            return Some(Effect::KillSession(name));
                        }
                        Some(ExCommand::ConfigOpen) => self.open_config(),
                        Some(ExCommand::ConfigReload) => return Some(Effect::ReloadConfig),
                        Some(ExCommand::ConfigSet(key, value)) => {
                            return Some(Effect::SetConfig(key, value));
                        }
                        Some(ExCommand::Connect(alias)) => return Some(Effect::Connect(alias)),
                        Some(ExCommand::Disconnect(alias)) => {
                            return Some(Effect::Disconnect(alias));
                        }
                        Some(ExCommand::Upgrade) => return Some(Effect::Upgrade),
                        None => {}
                    },
                    PromptKind::Rename => {
                        let osc_titles = self.config.osc_titles;
                        let win = self
                            .windows
                            .get_mut(&self.focus)
                            .expect("focused window exists");
                        let tab = win.active_tab_mut();
                        if text.is_empty() {
                            tab.clear_name(osc_titles);
                        } else {
                            tab.set_name(text);
                        }
                    }
                    PromptKind::Search => {
                        if let Some(win) = self.windows.get_mut(&self.focus)
                            && !text.is_empty()
                        {
                            let tab = win.active_tab_mut();
                            if tab.scroll_mode() {
                                tab.search_for(text);
                            }
                        }
                    }
                }
            }
            CtKeyCode::Tab
                if matches!(self.prompt.as_ref().map(|p| &p.kind), Some(PromptKind::Ex)) =>
            {
                let current = self.prompt.as_ref().expect("prompt is open").text();
                if let Some(text) = ex::complete(&current)
                    && text != current
                {
                    self.open_prompt(PromptKind::Ex, text);
                }
            }
            _ => {
                let prompt = self.prompt.as_mut().expect("prompt is open");
                prompt.textarea.input(ratatui_textarea::Input::from(key));
            }
        }
        None
    }

    /// Scrollback included. A failed write is dropped, since there is no
    /// error surface yet.
    fn write_tab_content(&mut self, path: &std::path::Path) {
        let tab = self.windows[&self.focus].active_tab();
        let screen = tab.engine.screen();
        // `scrollback_rows` counts every row, visible grid included.
        let all = 0..screen.scrollback_rows();
        let mut out = String::new();
        for line in screen.lines_in_phys_range(all) {
            out.push_str(line.as_str().trim_end());
            out.push('\n');
        }
        // The grid's blank tail rows aren't content.
        let trimmed = out.trim_end_matches('\n');
        let out = if trimmed.is_empty() {
            String::new()
        } else {
            format!("{trimmed}\n")
        };
        let path = expand_tilde(path);
        if std::fs::write(&path, &out).is_err() {
            return;
        }
        // A relative path resolves against the server's directory, so show
        // where it really landed.
        let full = std::fs::canonicalize(&path).unwrap_or(path);
        self.message = Some(format!(
            "wrote {} ({})",
            full.display(),
            count(out.len(), "byte")
        ));
        self.force_redraw = true;
    }

    fn split(&mut self, kind: SplitKind) {
        // The tree's rectangle, not the maximized override, decides what
        // fits.
        let Some(&(_, rect)) = self.layout_rects().iter().find(|(id, _)| *id == self.focus) else {
            return;
        };
        let (first, second, _) = layout::split_areas(kind, 0.5, rect);
        for half in [first, second] {
            if half.width < MIN_COLS || half.height < MIN_ROWS {
                return;
            }
        }
        let id = self.next_window_id;
        let beside = self.windows[&self.focus].active_tab().id;
        // If the shell can't spawn, keep the current layout.
        let Ok(tab) = self.spawn_tab(content_rect(second), Some(beside)) else {
            return;
        };
        self.next_window_id += 1;
        self.windows.insert(id, Window::with_tab(id, second, tab));
        layout::split_leaf(&mut self.tree, self.focus, kind, id);
        self.set_focus(id);
        self.force_redraw = true;
    }

    fn new_tab(&mut self) {
        let win = &self.windows[&self.focus];
        let rect = win.content_rect();
        let beside = win.active_tab().id;
        if let Ok(tab) = self.spawn_tab(rect, Some(beside)) {
            self.push_tab(tab);
        }
    }

    /// Spawns on the session's host, starting in `beside`'s working
    /// directory when given.
    fn spawn_tab(&self, rect: Rect, beside: Option<TabId>) -> anyhow::Result<Tab> {
        let beside = beside.and_then(|id| {
            self.windows
                .values()
                .find_map(|w| w.tabs.iter().find(|t| t.id == id))
        });
        let Some(host) = &self.host else {
            let cwd = beside.and_then(Tab::working_dir);
            return Tab::spawn(rect, cwd, self.tx.clone());
        };
        if !host.link.connected() {
            anyhow::bail!("host unreachable");
        }
        let token = host::next_token();
        host.link.send(HubMsg::Spawn {
            token,
            session: host.remote,
            cwd_of: beside.and_then(Tab::wire),
            cols: rect.width.max(1),
            rows: rect.height.max(1),
        });
        Ok(Tab::remote_placeholder(host.link.clone(), token, rect))
    }

    fn open_config(&mut self) {
        if self.is_remote() {
            self.show_message(
                "config-open edits this host's config, so it needs a local session".into(),
            );
            return;
        }
        let editor = std::env::var("EDITOR").unwrap_or_default();
        let mut argv: Vec<&str> = editor.split_whitespace().collect();
        let fallback = argv.is_empty();
        if fallback {
            argv.push("vim");
        }
        let Some(path) = config::path() else {
            return;
        };
        let path = path.to_string_lossy();
        argv.push(&path);
        let win = &self.windows[&self.focus];
        let cwd = win.active_tab().working_dir();
        match Tab::spawn_argv(win.content_rect(), cwd, &argv, self.tx.clone()) {
            Ok(tab) => self.push_tab(tab),
            Err(_) if fallback => {
                self.show_message("$EDITOR is not set and vim was not found".into());
            }
            Err(_) => {}
        }
    }

    /// Appends `tab` to the focused window and makes it active.
    fn push_tab(&mut self, tab: Tab) {
        let win = self
            .windows
            .get_mut(&self.focus)
            .expect("focused window exists");
        win.tabs.push(tab);
        win.active = win.tabs.len() - 1;
        self.drop_selection_in(self.focus);
        self.force_redraw = true;
    }

    /// Steps the focused window's active tab, as prefix+`n`/`p` do.
    pub fn cycle_focused_tab(&mut self, step: isize) {
        self.cycle_tab(step);
    }

    fn cycle_tab(&mut self, step: isize) {
        let win = self
            .windows
            .get_mut(&self.focus)
            .expect("focused window exists");
        let len = win.tabs.len() as isize;
        win.active = (win.active as isize + step).rem_euclid(len) as usize;
        self.drop_selection_in(self.focus);
        self.force_redraw = true;
    }

    fn select_tab(&mut self, index: usize) {
        let win = self
            .windows
            .get_mut(&self.focus)
            .expect("focused window exists");
        if index >= win.tabs.len() || index == win.active {
            return;
        }
        win.active = index;
        self.drop_selection_in(self.focus);
        self.force_redraw = true;
    }

    fn tab_badge_at(&self, id: WindowId, pos: Position) -> Option<usize> {
        let chrome = self.view.chrome.iter().find(|c| c.window == id)?;
        let bar = chrome.tab_bar;
        if bar.height == 0 || pos.y != bar.y {
            return None;
        }
        chrome
            .tabs
            .iter()
            .find(|b| b.span.contains(&pos.x))
            .map(|b| b.index)
    }

    /// Each control's click target is its glyph plus the space before it.
    fn control_at(&self, id: WindowId, pos: Position) -> Option<Control> {
        let chrome = self.view.chrome.iter().find(|c| c.window == id)?;
        let controls = chrome.controls?;
        if !controls.contains(pos) {
            return None;
        }
        Some(match (pos.x - controls.x) / 2 {
            0 => Control::Minimize,
            1 => Control::Maximize,
            _ => Control::Exit,
        })
    }

    fn minimized_title_at(&self, pos: Position) -> Option<WindowId> {
        let status = self.view.status.as_ref()?;
        if pos.y != status.row.y {
            return None;
        }
        status
            .minimized
            .iter()
            .find(|t| t.span.contains(&pos.x))
            .map(|t| t.id)
    }

    fn indicator_at(&self, pos: Position) -> Option<Indicator> {
        let status = self.view.status.as_ref()?;
        let (_, span) = status.indicator.as_ref()?;
        if pos.y != status.row.y || !span.contains(&pos.x) {
            return None;
        }
        self.indicator.clone()
    }

    /// Titles two cells apart between `x` and `limit`, shrunk like tab
    /// names, and where a `›` goes when some don't fit.
    fn minimized_titles(&self, mut x: u16, limit: u16) -> (Vec<MinimizedTitle>, Option<u16>) {
        let titles: Vec<(WindowId, &str)> = self
            .minimized
            .iter()
            .filter_map(|id| Some((*id, self.windows.get(id)?.active_tab().name.as_str())))
            .collect();
        let lens: Vec<usize> = titles.iter().map(|(_, n)| n.chars().count()).collect();
        let avail = limit.saturating_sub(x) as usize;
        let (widths, shown) = title_widths(&lens, avail);
        let mut out = Vec::with_capacity(shown);
        for (&(id, name), &w) in titles.iter().zip(&widths).take(shown) {
            let start = x + 2;
            x = start + w as u16;
            out.push(MinimizedTitle {
                id,
                name: truncate_name(name, w),
                span: start..x,
            });
        }
        let more = (shown < titles.len() && avail >= 2).then_some(x + 1);
        (out, more)
    }

    fn click_control(&mut self, id: WindowId, control: Control) {
        match control {
            Control::Minimize => self.minimize_window(id),
            Control::Maximize => self.toggle_maximize(id),
            Control::Exit => self.kill_window(id),
        }
    }

    fn minimize_window(&mut self, id: WindowId) {
        let ids = layout::leaves(&self.tree);
        if ids.len() <= 1 || !ids.contains(&id) {
            return;
        }
        if self.maximized == Some(id) {
            self.maximized = None;
        }
        self.transitions.forget(id);
        self.drop_selection_in(id);
        if self.focus == id {
            let pos = ids.iter().position(|i| *i == id).unwrap_or(0);
            self.set_focus(ids[(pos + 1) % ids.len()]);
        }
        let tree = std::mem::replace(&mut self.tree, Node::Leaf(self.focus));
        if let Some(tree) = layout::remove_leaf(tree, id) {
            self.tree = tree;
        }
        self.minimized.push(id);
        self.force_redraw = true;
    }

    /// Restores the most recently minimized window, so minimizing and
    /// restoring work like a stack.
    fn restore_last_minimized(&mut self) {
        let Some(&id) = self.minimized.last() else {
            return;
        };
        self.restore_window(id);
        if self.minimized.last() == Some(&id) {
            self.show_message("no room to restore the window here".into());
        }
    }

    /// Splits the focused window. Fails silently if the halves would be
    /// too small.
    fn restore_window(&mut self, id: WindowId) {
        let Some(pos) = self.minimized.iter().position(|m| *m == id) else {
            return;
        };
        let Some(&(_, rect)) = self.layout_rects().iter().find(|(w, _)| *w == self.focus) else {
            return;
        };
        let kind = if rect.width > rect.height {
            SplitKind::SideBySide
        } else {
            SplitKind::Stacked
        };
        let (first, second, _) = layout::split_areas(kind, 0.5, rect);
        for half in [first, second] {
            if half.width < MIN_COLS || half.height < MIN_ROWS {
                return;
            }
        }
        self.minimized.remove(pos);
        layout::split_leaf(&mut self.tree, self.focus, kind, id);
        self.set_focus(id);
        self.force_redraw = true;
    }

    fn kill_window(&mut self, id: WindowId) {
        if let Some(win) = self.windows.get_mut(&id) {
            for tab in &mut win.tabs {
                tab.kill();
            }
        }
    }

    /// Call when the window's visible content changes.
    fn drop_selection_in(&mut self, window: WindowId) {
        if self.selection.as_ref().is_some_and(|s| s.window == window) {
            self.selection = None;
        }
    }

    fn set_focus(&mut self, id: WindowId) {
        if id != self.focus && self.config.dim_unfocused && self.windows.contains_key(&self.focus) {
            self.transitions
                .dim(self.focus, self.config.palette, self.term_colors);
        }
        self.transitions.undim(id);
        self.focus = id;
        if self.maximized.is_some_and(|m| m != id) {
            self.set_maximized(None);
        }
    }

    fn toggle_maximize(&mut self, id: WindowId) {
        self.set_maximized((self.maximized != Some(id)).then_some(id));
    }

    fn set_maximized(&mut self, target: Option<WindowId>) {
        if target == self.maximized {
            return;
        }
        if self.config.layout_transitions {
            let full = tree_area(self.area);
            let tree_rect = |s: &Self, id: WindowId| {
                s.layout_rects()
                    .iter()
                    .find(|(w, _)| *w == id)
                    .map(|(_, rect)| *rect)
            };
            // A toggle mid-transition picks up from where the window is.
            let underway = |s: &Self, id: WindowId| {
                s.transitions
                    .zoom_state()
                    .filter(|z| z.window == id)
                    .map(Zoom::rect)
            };
            match (self.maximized, target) {
                (None, Some(id)) => {
                    if let Some(from) = underway(self, id).or_else(|| tree_rect(self, id)) {
                        self.transitions.zoom(id, from, full, None);
                    }
                }
                (Some(id), None) => {
                    let from = underway(self, id).unwrap_or(full);
                    if let (Some(to), Some(snapshot)) =
                        (tree_rect(self, id), self.snapshot_window(id))
                    {
                        self.transitions.zoom(id, from, to, Some(snapshot));
                    }
                }
                _ => {}
            }
        }
        self.maximized = target;
        self.force_redraw = true;
    }

    fn snapshot_window(&self, id: WindowId) -> Option<Buffer> {
        let win = self.windows.get(&id)?;
        let mut buf = Buffer::empty(win.rect);
        render_window(win, &self.config.palette, &mut buf);
        if let Some(chrome) = self.view.chrome.iter().find(|c| c.window == id) {
            render_tab_bar(
                chrome,
                self.focus,
                &self.config,
                &self.term_colors,
                &mut buf,
                self.view.elapsed,
                false,
            );
        }
        if self.config.dim_unfocused && id != self.focus {
            palette::fade(
                &mut buf,
                win.rect,
                &self.config.palette,
                &self.term_colors,
                palette::DIM,
            );
        }
        Some(buf)
    }

    /// From the tree, ignoring the maximized override.
    fn layout_rects(&self) -> Vec<(WindowId, Rect)> {
        layout::compute(&self.tree, tree_area(self.area)).0
    }

    fn focus_dir(&mut self, dir: Dir) {
        let rects = self.layout_rects();
        let Some(&(_, from)) = rects.iter().find(|(id, _)| *id == self.focus) else {
            return;
        };
        if let Some(id) = layout::spatial_neighbor(&rects, from, dir) {
            self.set_focus(id);
            self.force_redraw = true;
        }
    }

    /// Focus follows the moved tab.
    fn move_tab_dir(&mut self, dir: Dir) -> bool {
        let rects = self.layout_rects();
        let Some(&(_, from)) = rects.iter().find(|(id, _)| *id == self.focus) else {
            return false;
        };
        let Some(dest) = layout::spatial_neighbor(&rects, from, dir) else {
            return false;
        };
        let source = self.focus;
        let win = self
            .windows
            .get_mut(&source)
            .expect("focused window exists");
        let tab = win.tabs.remove(win.active);
        if win.active == win.tabs.len() && win.active > 0 {
            win.active -= 1;
        }
        let emptied = win.tabs.is_empty();
        self.drop_selection_in(source);
        self.drop_selection_in(dest);
        let dest_win = self.windows.get_mut(&dest).expect("adjacent window exists");
        dest_win.tabs.push(tab);
        dest_win.active = dest_win.tabs.len() - 1;
        let content = dest_win.content_rect();
        dest_win.active_tab_mut().resize(content);
        self.set_focus(dest);
        if emptied {
            self.windows.remove(&source);
            let tree = std::mem::replace(&mut self.tree, Node::Leaf(self.focus));
            if let Some(tree) = layout::remove_leaf(tree, source) {
                self.tree = tree;
            }
        }
        self.force_redraw = true;
        true
    }

    fn swap_dir(&mut self, dir: Dir) {
        let rects = self.layout_rects();
        let Some(&(_, from)) = rects.iter().find(|(id, _)| *id == self.focus) else {
            return;
        };
        let Some(other) = layout::spatial_neighbor(&rects, from, dir) else {
            return;
        };
        if layout::swap_leaves(&mut self.tree, self.focus, other) {
            self.force_redraw = true;
        }
    }

    fn close_window(&mut self) {
        self.kill_window(self.focus);
    }

    /// Kill every other window's processes. The exit events collapse the tree.
    fn only_window(&mut self) {
        let focus = self.focus;
        for (_, win) in self.windows.iter_mut().filter(|(id, _)| **id != focus) {
            for tab in &mut win.tabs {
                tab.kill();
            }
        }
    }

    /// Move the focused window's boundary one cell in `dir`.
    fn resize_focused(&mut self, dir: Dir) {
        if layout::resize_toward(&mut self.tree, tree_area(self.area), self.focus, dir) {
            self.force_redraw = true;
        }
    }

    pub fn pty_exited(&mut self, id: TabId) -> Option<Effect> {
        let win_id = self
            .windows
            .values()
            .find(|w| w.tabs.iter().any(|t| t.id == id))?
            .id;
        let win = self.windows.get_mut(&win_id).expect("window exists");
        if win.tabs.len() > 1 {
            let idx = win
                .tabs
                .iter()
                .position(|t| t.id == id)
                .expect("tab exists");
            let active_exited = idx == win.active;
            let mut tab = win.tabs.remove(idx);
            tab.wait();
            if idx < win.active || win.active == win.tabs.len() {
                win.active -= 1;
            }
            if active_exited {
                self.drop_selection_in(win_id);
            }
            self.force_redraw = true;
            return None;
        }
        let mut win = self.windows.remove(&win_id).expect("window exists");
        win.tabs.pop().expect("last tab exists").wait();
        self.collapse_window(win_id)
    }

    /// The window must already be out of `windows`.
    fn collapse_window(&mut self, win_id: WindowId) -> Option<Effect> {
        self.transitions.forget(win_id);
        if self.windows.is_empty() {
            return Some(Effect::Ended);
        }
        self.drop_selection_in(win_id);
        // The tree never held a minimized window.
        if let Some(pos) = self.minimized.iter().position(|m| *m == win_id) {
            self.minimized.remove(pos);
            self.force_redraw = true;
            return None;
        }
        let ids = layout::leaves(&self.tree);
        // The oldest minimized window takes over rather than the session
        // ending under it.
        if ids == [win_id] {
            let restored = self.minimized.remove(0);
            self.tree = Node::Leaf(restored);
            self.set_focus(restored);
            self.force_redraw = true;
            return None;
        }
        if self.maximized == Some(win_id) {
            self.maximized = None;
        }
        // Refocus before the leaf leaves the tree.
        if self.focus == win_id {
            let pos = ids.iter().position(|i| *i == win_id).unwrap_or(0);
            self.set_focus(ids[(pos + 1) % ids.len()]);
        }
        let tree = std::mem::replace(&mut self.tree, Node::Leaf(self.focus));
        if let Some(tree) = layout::remove_leaf(tree, win_id) {
            self.tree = tree;
        }
        self.force_redraw = true;
        None
    }

    /// The flag is true when removing the tab emptied the session.
    pub fn extract_tab(&mut self, id: TabId) -> Option<(Tab, bool)> {
        let (win_id, idx) = self.locate_tab(id)?;
        let win = self.windows.get_mut(&win_id).expect("window exists");
        if win.tabs.len() > 1 {
            let active_removed = idx == win.active;
            let tab = win.tabs.remove(idx);
            if idx < win.active || win.active == win.tabs.len() {
                win.active -= 1;
            }
            if active_removed {
                self.drop_selection_in(win_id);
            }
            self.force_redraw = true;
            return Some((tab, false));
        }
        let mut win = self.windows.remove(&win_id).expect("window exists");
        let tab = win.tabs.pop().expect("last tab exists");
        let ended = matches!(self.collapse_window(win_id), Some(Effect::Ended));
        self.force_redraw = true;
        Some((tab, ended))
    }

    pub fn insert_tab(&mut self, tab: Tab) {
        self.drop_selection_in(self.focus);
        let win = self
            .windows
            .get_mut(&self.focus)
            .expect("focused window exists");
        win.tabs.push(tab);
        win.active = win.tabs.len() - 1;
        let content = win.content_rect();
        win.active_tab_mut().resize(content);
        self.force_redraw = true;
    }

    pub fn needs_redraw(&self) -> bool {
        self.force_redraw
            || self.clock != clock_now()
            || self.has_animation()
            || self.windows.values().any(|w| {
                // Minimized windows don't draw.
                if self.minimized.contains(&w.id) {
                    return false;
                }
                let tab = w.active_tab();
                tab.engine.current_seqno() != tab.drawn_seqno
            })
    }

    pub fn has_transition(&self) -> bool {
        self.transitions.running() || self.pet_fade(Instant::now()) < 1.0
    }

    /// The indicator always shimmers and the connecting spinner always
    /// turns, so each counts on its own, as do summary groups for agents
    /// in other sessions.
    pub fn has_animation(&self) -> bool {
        self.indicator.is_some()
            || self.connecting.is_some()
            || self.pet.is_some()
            || self.summary.iter().any(|&(state, count)| {
                count > 0
                    && matches!(
                        state,
                        agent::Status::Working | agent::Status::Waiting | agent::Status::Blocked
                    )
            })
            || self.transitions.running()
            || self.rules.iter().any(|g| matches!(g, Graphic::Twinkle(_)))
            || self.windows.values().any(|w| {
                !self.minimized.contains(&w.id)
                    && w.tabs
                        .iter()
                        .any(|t| t.agent.as_ref().is_some_and(agent::Tracker::animated))
            })
    }

    /// `overlay` draws over the session's frame, where the session's area
    /// leaves room.
    pub fn draw_frame(
        &mut self,
        tui: &mut Terminal<FdBackend>,
        cursor: bool,
        overlay: impl FnOnce(&mut Buffer),
    ) -> anyhow::Result<()> {
        self.compute_view();
        tui.draw(|frame| {
            self.render(frame, cursor);
            overlay(frame.buffer_mut());
            // The image can't take part in a transition or sit under a
            // popover, so it steps aside for both.
            let covered = self.transitions.running()
                || self.view.prompt.is_some()
                || self.view.hints.is_some();
            self.pet_cells = pet::rect(self.area).filter(|_| self.pet.is_some() && !covered);
            if self.pet_cells.is_some() && self.pet_covered {
                self.pet_returned = Some(Instant::now());
            }
            self.pet_covered = self.pet.is_some() && covered;
            if let Some(rect) = self.pet_cells {
                let buf = frame.buffer_mut();
                for pos in rect.positions() {
                    let Some(cell) = buf.cell_mut(pos) else {
                        continue;
                    };
                    match self.pet {
                        // The image is clear around the sprite, so the
                        // cells under it go blank.
                        Some(pet::Image::Kitty) => {
                            cell.reset();
                        }
                        _ => {
                            cell.set_diff_option(CellDiffOption::Skip);
                        }
                    }
                }
            }
        })?;
        self.force_redraw = false;
        for win in self.windows.values_mut() {
            let tab = win.active_tab_mut();
            tab.drawn_seqno = tab.engine.current_seqno();
        }
        Ok(())
    }

    /// Unlike `draw_frame`, leaves the seqno bookkeeping alone. Without
    /// `with_status`, leaves out the bottom row.
    pub fn render_preview(&mut self, buf: &mut Buffer, area: Rect, with_status: bool) {
        let full = self.area;
        if full.width == 0 || full.height == 0 {
            return;
        }
        self.previewing = true;
        self.compute_view();
        let mut tmp = Buffer::empty(full);
        self.render_to_buffer(&mut tmp);
        self.previewing = false;
        let rows = if with_status {
            full.height
        } else {
            full.height - 1
        };
        for y in 0..area.height.min(rows) {
            for x in 0..area.width.min(full.width) {
                if let (Some(dst), Some(src)) = (
                    buf.cell_mut(Position::new(area.x + x, area.y + y)),
                    tmp.cell(Position::new(full.x + x, full.y + y)),
                ) {
                    *dst = src.clone();
                }
            }
        }
    }

    /// Only the status line or message, where `draw_frame` puts it.
    pub fn render_bottom_row(&mut self, buf: &mut Buffer) {
        self.compute_view();
        render_bottom(&self.view, &self.config.palette, &self.term_colors, buf);
    }

    fn compute_view(&mut self) {
        let now = Instant::now();
        self.transitions.tick(now);
        let tree = tree_area(self.area);
        let zooming = self.transitions.zoom_state().map(|z| z.window);
        let (rects, separators) = match self.maximized {
            Some(id) if zooming != Some(id) => (vec![(id, tree)], Vec::new()),
            // The rest stay laid out under a window growing to full size.
            Some(id) => {
                let (mut rects, separators) = layout::compute(&self.tree, tree);
                for (win, rect) in &mut rects {
                    if *win == id {
                        *rect = tree;
                    }
                }
                (rects, separators)
            }
            None => layout::compute(&self.tree, tree),
        };
        let yanked = self.yanked.clone();
        let palette = self.config.palette;
        // An active tab is in view, so its activity has been seen.
        for win in self.windows.values_mut() {
            win.active_tab_mut().activity = None;
        }
        let mut chrome = Vec::with_capacity(rects.len());
        for (id, rect) in rects {
            let Some(win) = self.windows.get_mut(&id) else {
                continue;
            };
            win.rect = rect;
            win.reconcile();
            // The focused tab counts as seen once rendered.
            if id == self.focus {
                win.active_tab_mut().mark_seen();
            }
            let progress = win.active_tab().progress();
            // A dragged tab shows in the place it would land.
            let drag = self.tab_drag.as_ref().filter(|d| d.window == id && d.moved);
            let mut order: Vec<usize> = (0..win.tabs.len()).collect();
            if let Some(d) = drag
                && let Some(to) = d.target
                && d.index < order.len()
                && to < order.len()
            {
                let from = order.remove(d.index);
                order.insert(to, from);
            }
            let shown: Vec<&Tab> = order.iter().map(|&j| &win.tabs[j]).collect();
            let active = order.iter().position(|&j| j == win.active).unwrap_or(0);
            let bar = win.tab_bar_rect();
            // Room for the controls past the two-cell rule lead-in.
            let controls = (bar.height > 0 && bar.width >= CONTROLS_WIDTH + 2)
                .then(|| Rect::new(bar.right() - CONTROLS_WIDTH, bar.y, CONTROLS_WIDTH, 1));
            let badges_end = controls.map_or(bar.right(), |c| c.x);
            let visuals: Vec<Option<agent::Visual>> = shown
                .iter()
                .map(|t| t.agent.as_ref().map(|a| a.visual(now)))
                .collect();
            let marks: Vec<bool> = shown.iter().map(|t| yanked.contains(&t.id)).collect();
            let dots: Vec<Option<Activity>> = shown
                .iter()
                .map(|t| t.activity.filter(|_| t.agent.is_none()))
                .collect();
            let fixed: Vec<usize> = visuals
                .iter()
                .zip(&marks)
                .zip(&dots)
                .enumerate()
                .map(|(i, ((v, &mark), dot))| {
                    format!(" {}:", i).chars().count()
                        + v.as_ref().map_or(0, |v| 1 + v.text.chars().count())
                        + mark as usize
                        + dot.is_some() as usize * 2
                        + 1
                })
                .collect();
            let fixed_total: usize = fixed.iter().sum();
            let name_lens: Vec<usize> = shown.iter().map(|t| t.name.chars().count()).collect();
            let floors: Vec<usize> = name_lens.iter().map(|&l| l.min(MIN_NAME_WIDTH)).collect();
            let avail = badges_end.saturating_sub(bar.x.saturating_add(2)) as usize;
            let (widths, run) = if fixed_total + floors.iter().sum::<usize>() <= avail {
                self.bar_start.remove(&id);
                let widths = allocate_name_widths(&name_lens, avail - fixed_total);
                (widths, 0..win.tabs.len())
            } else {
                let sizes: Vec<usize> = fixed.iter().zip(&floors).map(|(f, n)| f + n).collect();
                let start = self.bar_start.get(&id).copied().unwrap_or(0);
                let run = visible_run(&sizes, avail, active, start);
                self.bar_start.insert(id, run.start);
                (floors, run)
            };
            let more_left = run.start > 0;
            let more_right = run.end < win.tabs.len();
            // Spans must match render_tab_bar's layout.
            let mut next_x = bar
                .x
                .saturating_add(2 + 2 * more_left as u16)
                .min(badges_end);
            let tabs: Vec<TabBadge> = shown
                .iter()
                .zip(visuals)
                .enumerate()
                .skip(run.start)
                .take(run.len())
                .map(|(i, (tab, agent))| {
                    let name = truncate_name(&tab.name, widths[i]);
                    let mut width = format!(" {}:{}", i, name).chars().count() as u16;
                    width += marks[i] as u16;
                    width += dots[i].is_some() as u16 * 2;
                    if let Some(visual) = &agent {
                        width += 1 + visual.text.chars().count() as u16;
                    }
                    width += 1;
                    let start = next_x;
                    next_x = next_x.saturating_add(width).min(badges_end);
                    TabBadge {
                        index: i,
                        active: i == active,
                        name,
                        yanked: marks[i],
                        activity: dots[i],
                        agent,
                        span: start..next_x,
                    }
                })
                .collect();
            let status = tabs
                .iter()
                .find(|badge| badge.active)
                .and_then(|badge| badge.agent.as_ref())
                .map(|visual| (visual.status, visual.anim));
            // A waiting tab is quiet while its background work runs on.
            let waiting = matches!(status, Some((agent::Status::Waiting, _)));
            let phase = win.active_tab_mut().advance_shimmer(now, waiting);
            let pace = win.active_tab().shimmer_pace();
            let rule = match (progress, status) {
                // A program with no agent status still reports progress
                // on work in flight.
                (Some(percent), status) => Rule::Progress {
                    percent,
                    color: palette.status(status.map_or(agent::Status::Working, |(s, _)| s)),
                },
                (None, Some((status, Anim::Shimmer))) => Rule::Shimmer {
                    phase,
                    pace,
                    color: palette.status(status),
                    tide: waiting.then(pet::clock),
                },
                (None, Some((agent::Status::Done, _))) => Rule::Done {
                    color: palette.status(agent::Status::Done),
                    step: pet::clock() / graphics::STAR_STEP,
                },
                (None, Some((status, Anim::Breathe))) => Rule::Breathe {
                    color: palette.status(status),
                    jolt: pet::blocked_shake(pet::clock()),
                },
                (None, _) => Rule::Plain,
            };
            chrome.push(Chrome {
                window: id,
                tab_bar: bar,
                tabs,
                more_left,
                more_right,
                scroll: scroll_label(win.active_tab()),
                rule,
                controls,
                maximized: self.maximized == Some(id),
                hover: self
                    .hover
                    .and_then(|(win, control)| (win == id).then_some(control)),
            });
        }
        self.clock = clock_now();
        let prompt = self.compute_prompt_chrome();
        // A prompt outranks a message, which outranks the status line.
        let message = (prompt.is_none() && self.area.height > 0 && self.area.width > 0)
            .then(|| {
                self.message
                    .as_ref()
                    .map(|text| (self.bottom_row(), text.clone()))
            })
            .flatten();
        let status =
            (prompt.is_none() && message.is_none() && self.area.height > 0 && self.area.width > 0)
                .then(|| {
                    let row = self.bottom_row();
                    let name_end = row
                        .x
                        .saturating_add(1 + self.name.chars().count() as u16)
                        .min(row.right());
                    let host = match &self.connecting {
                        Some(alias) => format!("{} {alias}", spinner_frame()),
                        None => HOSTNAME.clone(),
                    };
                    let width = |s: &str| s.chars().count() as u16;
                    // Right to left, two spaces apart: the hostname and
                    // clock, the summary, then the indicator. Each places
                    // only if it clears the session name.
                    let floor = name_end.saturating_add(2);
                    let place =
                        |end: u16, len: u16| end.checked_sub(len).filter(|&start| start >= floor);
                    let right_len = width(&host) + 2 + width(&self.clock) + 1;
                    let mut end = row.right().saturating_sub(right_len + 2);
                    let summary = place(end, width(&summary_text(&self.summary)))
                        .filter(|_| !self.summary.is_empty())
                        .map(|start| {
                            end = start.saturating_sub(2);
                            (self.summary.clone(), start)
                        });
                    // A connect in progress outranks the indicator.
                    let indicator = self
                        .indicator
                        .as_ref()
                        .filter(|_| self.connecting.is_none())
                        .and_then(|ind| {
                            let start = place(end, width(&ind.text))?;
                            Some((ind.text.clone(), start..start + width(&ind.text)))
                        });
                    if let Some((_, span)) = &indicator {
                        end = span.start.saturating_sub(2);
                    }
                    let (minimized, more_titles) = self.minimized_titles(name_end, end);
                    StatusChrome {
                        row,
                        name: self.name.clone(),
                        minimized,
                        more_titles,
                        host,
                        clock: self.clock.clone(),
                        indicator,
                        summary,
                    }
                });
        self.view = View {
            separators,
            chrome,
            status,
            message,
            prompt,
            hints: self.compute_hint_chrome(),
            elapsed: anim::elapsed(),
        };
    }

    /// Bottom-right corner, one row above the status row.
    fn compute_hint_chrome(&self) -> Option<HintChrome> {
        let path = self.chord.as_ref()?;
        let rows = self.config.keys.node_at(path)?.hints();
        let width = |s: &str| s.chars().count() as u16;
        let key_width = rows.iter().map(|(keys, _)| width(keys)).max()?;
        let body = rows
            .iter()
            .map(|(_, desc)| key_width + 2 + width(desc))
            .max()?;
        // One cell of border plus one of margin on each side.
        let w = body + 4;
        let h = rows.len() as u16 + 2;
        let rect = self.area.intersection(Rect::new(
            self.area.right().saturating_sub(w),
            self.area.bottom().saturating_sub(h + 1),
            w,
            h,
        ));
        Some(HintChrome {
            rect,
            key_width,
            rows,
        })
    }

    /// The status line's row: from the screen's left edge, under any
    /// sidebar, except in a preview, which keeps it to the session's area.
    fn bottom_row(&self) -> Rect {
        let x = if self.previewing { self.area.x } else { 0 };
        Rect::new(
            x,
            self.area.bottom() - 1,
            self.area.right().saturating_sub(x),
            1,
        )
    }

    fn compute_prompt_chrome(&self) -> Option<PromptChrome> {
        let prompt = self.prompt.as_ref()?;
        let label = prompt.label();
        let label_len = label.chars().count() as u16;
        if self.area.height == 0 || self.area.width <= label_len {
            return None;
        }
        let line = self.bottom_row();
        let input = Rect {
            x: line.x + label_len,
            width: line.width - label_len,
            ..line
        };
        let suggestions = match prompt.kind {
            PromptKind::Ex => ex::suggestions(&prompt.text()),
            PromptKind::Rename | PromptKind::Search => Vec::new(),
        };
        // Above the line, within the layout's columns.
        let suggestion_row = (!suggestions.is_empty() && self.area.height >= 2)
            .then(|| Rect::new(self.area.x, line.y - 1, self.area.width, 1));
        Some(PromptChrome {
            line,
            label,
            input,
            suggestions,
            suggestion_row,
        })
    }

    /// Draws from `self.view` and engine state only, with no geometry math.
    fn render_to_buffer(&mut self, buf: &mut Buffer) {
        let config = &self.config;
        let palette = &config.palette;
        let colors = &self.term_colors;
        let transitions = &mut self.transitions;
        // A preview is a picture of the session, not the session on screen.
        // A transition moves and recolors cells, so nothing under it is
        // where an image would expect it, and the rule keeps to cells.
        let images = self
            .graphics_cell
            .filter(|_| !self.previewing && config.graphics);
        let graphics = images.is_some() && !transitions.running();
        // An image dims an unfocused window where its background is known
        // and nothing is drawn over it, which the image would dim too.
        let popovers = [
            self.view.prompt.as_ref().map(|p| p.line),
            self.view.prompt.as_ref().and_then(|p| p.suggestion_row),
            self.view.hints.as_ref().map(|h| h.rect),
        ];
        let veil = images
            .filter(|_| !transitions.covering())
            .zip(colors.bg)
            .map(|(cell, bg)| (cell, palette::darkened(bg, DIM_TINT)));
        let veiled = |rect: Rect| {
            veil.filter(|&(cell, _)| {
                rect.height >= 2 * graphics::DIM_BAND
                    && rect.width >= 2 * graphics::dim_band_cols(cell)
                    && !popovers.iter().flatten().any(|p| near(*p, rect))
            })
        };
        let mut dims: Vec<Graphic> = Vec::new();
        let mut rules: Vec<(RuleMark, Rect)> = Vec::new();
        let zooming = transitions.zoom_state().map(|z| z.window);
        let hidden = |id: WindowId| {
            self.minimized.contains(&id)
                || self
                    .maximized
                    .is_some_and(|m| m != id && zooming != Some(m))
        };
        for win in self.windows.values() {
            if hidden(win.id) {
                continue;
            }
            match transitions.live(win.id) {
                Some(frame) => {
                    let mut frame = frame.borrow_mut();
                    *frame = Buffer::empty(win.rect);
                    render_window(win, palette, &mut frame);
                }
                None => render_window(win, palette, buf),
            }
        }
        for chrome in &self.view.chrome {
            let Some(win) = self.windows.get(&chrome.window) else {
                continue;
            };
            let unfocused = config.dim_unfocused && chrome.window != self.focus;
            let frame = transitions.live(chrome.window);
            let mut rule = None;
            let mut paint = |buf: &mut Buffer| {
                rule = render_tab_bar(
                    chrome,
                    self.focus,
                    config,
                    colors,
                    buf,
                    self.view.elapsed,
                    graphics,
                );
                if unfocused && let Some((_, color)) = veiled(win.rect) {
                    // The cells keep their colors under the image.
                    let alpha = transitions.dim_alpha(chrome.window).unwrap_or(1.0);
                    dims.push(Graphic::Dim(Dim {
                        at: (win.rect.x, win.rect.y),
                        size: (win.rect.width, win.rect.height),
                        level: (alpha * f32::from(graphics::DIM_LAYERS)).round() as u8,
                        color,
                    }));
                } else if unfocused {
                    match transitions.dim_mut(chrome.window) {
                        Some(fade) => {
                            fade.process(Duration::ZERO, buf, win.rect);
                            // The fade is part-way, so the rule's colors
                            // aren't known until it settles.
                            rule = None;
                        }
                        None => {
                            palette::fade(buf, win.rect, palette, colors, palette::DIM);
                            let faded = |c| palette::faded(c, palette, colors, palette::DIM);
                            rule = rule.take().map(|r| RuleMark {
                                fg: faded(r.fg),
                                kind: match r.kind {
                                    MarkKind::Comet { phase, lead, peak } => MarkKind::Comet {
                                        phase,
                                        lead,
                                        peak: faded(peak),
                                    },
                                    kind => kind,
                                },
                                ..r
                            });
                        }
                    }
                }
            };
            match frame {
                Some(frame) => paint(&mut frame.borrow_mut()),
                None => paint(buf),
            }
            if let Some(rule) = rule {
                rules.push((rule, chrome.tab_bar));
            }
        }
        if let Some(sel) = &self.selection
            && self.maximized.is_none_or(|id| id == sel.window)
            && let Some(win) = self.windows.get(&sel.window)
        {
            render_selection(sel, win.content_rect(), palette, buf);
        }
        for sep in &self.view.separators {
            render_separator(
                sep,
                palette::unfocused_rule(palette, colors, config.dim_unfocused),
                buf,
            );
        }
        // What an unreachable host last showed stays, dimmed.
        if self.offline {
            palette::fade(buf, tree_area(self.area), palette, colors, palette::DIM);
        }
        transitions.overlay(buf);
        render_bottom(&self.view, palette, colors, buf);
        if let Some(chrome) = &self.view.prompt {
            render_prompt_chrome(chrome, palette, buf);
            if let Some(prompt) = &self.prompt {
                prompt.textarea.render(chrome.input, buf);
            }
            if config.shadows {
                palette::shadow(buf, chrome.input, self.area, palette, colors);
            }
        }
        if let Some(hints) = &self.view.hints {
            render_hints(hints, palette, buf);
            if config.shadows {
                palette::shadow(buf, hints.rect, self.area, palette, colors);
            }
        }
        transitions.reveal(buf);
        if !self.previewing {
            let drawn: Vec<Graphic> = rules
                .iter()
                .filter_map(|(rule, bar)| rule_image(rule, *bar, buf))
                .chain(dims)
                .collect();
            // Stars change at the pace of the other animations.
            self.rules_moving = drawn.iter().any(|graphic| match graphic {
                Graphic::Jolt(_) | Graphic::Tide(_) => true,
                Graphic::Twinkle(_)
                | Graphic::Sheen(_)
                | Graphic::Wash(_)
                | Graphic::Glow(_)
                | Graphic::Dim(_) => false,
                Graphic::Comet(comet) => self.rules.iter().any(|old| match old {
                    Graphic::Comet(old) => {
                        (old.row, &old.bar) == (comet.row, &comet.bar)
                            && (old.phase, old.lead) != (comet.phase, comet.lead)
                    }
                    _ => false,
                }),
            });
            self.rules = drawn;
        }
        if transitions.prune() {
            self.force_redraw = true;
        }
    }

    fn render(&mut self, frame: &mut Frame, cursor: bool) {
        self.render_to_buffer(frame.buffer_mut());
        // The prompt's textarea draws its own cursor.
        if self.prompt.is_some() || !cursor {
            return;
        }
        // The cursor has no settled cell while the focused window is still
        // moving or the frame is still materializing.
        if self.transitions.materializing()
            || self.transitions.live(self.focus).is_some()
            || self
                .transitions
                .zoom_state()
                .is_some_and(|z| z.window == self.focus)
        {
            return;
        }
        // The engine cursor belongs to the live view, so a scrolled tab
        // shows none.
        let win = &self.windows[&self.focus];
        if win.active_tab().scroll_mode() {
            return;
        }
        let content = win.content_rect();
        let cursor = win.active_tab().engine.cursor_pos();
        if cursor.visibility == CursorVisibility::Visible {
            let (x, y) = (cursor.x as u16, cursor.y as u16);
            if x < content.width && y < content.height {
                frame.set_cursor_position(Position::new(content.x + x, content.y + y));
            }
        }
    }
}

fn render_tab(tab: &Tab, buf: &mut Buffer) {
    let rect = tab.rect;
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let screen = tab.engine.screen();
    let visible = tab.view_range();
    // Not `with_phys_lines`: at the pinned rev it mis-indexes the second
    // half of a wrapped line deque and panics.
    for (y, line) in screen.lines_in_phys_range(visible).iter().enumerate() {
        if y >= rect.height as usize {
            break;
        }
        for cell in line.visible_cells() {
            let x = cell.cell_index();
            if x >= rect.width as usize {
                break;
            }
            let pos = Position::new(rect.x + x as u16, rect.y + y as u16);
            if let Some(dst) = buf.cell_mut(pos) {
                dst.set_symbol(cell.str());
                dst.set_style(cell_style(cell.attrs()));
            }
        }
    }
}

/// Names that fit keep their full length, and the rest share what's left.
fn allocate_name_widths(lens: &[usize], budget: usize) -> Vec<usize> {
    let total: usize = lens.iter().sum();
    if total <= budget {
        return lens.to_vec();
    }
    // Binary search for the largest cap that fits.
    let fits = |cap: usize| lens.iter().map(|&l| l.min(cap)).sum::<usize>() <= budget;
    let (mut lo, mut hi) = (0, budget);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut alloc: Vec<usize> = lens.iter().map(|&l| l.min(lo)).collect();
    // Leftover cells go one each to the capped names, left to right.
    let mut spare = budget - alloc.iter().sum::<usize>();
    for (a, &l) in alloc.iter_mut().zip(lens) {
        if spare == 0 {
            break;
        }
        if *a < l {
            *a += 1;
            spare -= 1;
        }
    }
    alloc
}

/// Widths for titles of `lens`, each after a two-cell gap, within `avail`,
/// and how many show. Past their floors, only the leftmost whole titles
/// show, leaving room for a two-cell `›` marker.
fn title_widths(lens: &[usize], avail: usize) -> (Vec<usize>, usize) {
    let floors: Vec<usize> = lens.iter().map(|&l| l.min(MIN_NAME_WIDTH)).collect();
    let gaps = 2 * lens.len();
    if gaps + floors.iter().sum::<usize>() <= avail {
        return (allocate_name_widths(lens, avail - gaps), lens.len());
    }
    let mut used = 2;
    let shown = floors
        .iter()
        .take_while(|&&f| {
            used += 2 + f;
            used <= avail
        })
        .count();
    (floors, shown)
}

/// The place a tab dragged from `from` and moved `shift` columns takes: the
/// farthest badge its moved leading edge reaches a quarter of the way into.
fn drop_target(spans: &[(usize, std::ops::Range<u16>)], from: usize, shift: i32) -> Option<usize> {
    // In quarter cells, so a quarter of any width stays whole.
    let q = |x: u16| 4 * x as i32;
    let width = |s: &std::ops::Range<u16>| (s.end - s.start) as i32;
    let (_, span) = spans.iter().find(|(i, _)| *i == from)?;
    if shift > 0 {
        let edge = q(span.end) + 4 * shift;
        spans
            .iter()
            .filter(|(i, s)| *i > from && edge >= q(s.start) + width(s))
            .map(|(i, _)| *i)
            .max()
    } else {
        let edge = q(span.start) + 4 * shift;
        spans
            .iter()
            .filter(|(i, s)| *i < from && edge <= q(s.end) - width(s))
            .map(|(i, _)| *i)
            .min()
    }
}

/// Where the item at `i` ends up once the item at `from` moves to `to`.
fn moved_index(i: usize, from: usize, to: usize) -> usize {
    if i == from {
        to
    } else if from < i && i <= to {
        i - 1
    } else if to <= i && i < from {
        i + 1
    } else {
        i
    }
}

/// The tabs to show when `sizes` overflow `avail`: a run holding `active`,
/// moved from `start` only as far as needed. A two-cell marker, glyph and
/// space, sits on each side with tabs hidden past it.
fn visible_run(
    sizes: &[usize],
    avail: usize,
    active: usize,
    start: usize,
) -> std::ops::Range<usize> {
    let n = sizes.len();
    let cost = |s: usize, e: usize| -> usize {
        sizes[s..e].iter().sum::<usize>() + 2 * (s > 0) as usize + 2 * (e < n) as usize
    };
    let mut start = start.min(active);
    while start < active && cost(start, active + 1) > avail {
        start += 1;
    }
    let mut end = active + 1;
    while end < n && cost(start, end + 1) <= avail {
        end += 1;
    }
    // Room left at the end, such as after a close or a widen, goes to
    // tabs hidden on the left.
    while start > 0 && cost(start - 1, end) <= avail {
        start -= 1;
    }
    start..end
}

fn truncate_name(name: &str, width: usize) -> String {
    if name.chars().count() <= width {
        return name.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out: String = name.chars().take(width - 1).collect();
    out.push('…');
    out
}

fn render_window(win: &Window, palette: &Palette, buf: &mut Buffer) {
    let tab = win.active_tab();
    render_tab(tab, buf);
    render_matches(tab, palette, buf);
    if let Some(metrics) = tab.scroll_metrics() {
        render_scrollbar(win.content_rect(), metrics, palette, buf);
    }
}

fn scroll_label(tab: &Tab) -> Option<String> {
    if !tab.scroll_mode() {
        return None;
    }
    Some(match tab.search().map(<[_]>::len) {
        Some(1) => " scroll · 1 match ".to_string(),
        Some(n) => format!(" scroll · {n} matches "),
        None => " scroll ".to_string(),
    })
}

fn render_matches(tab: &Tab, palette: &Palette, buf: &mut Buffer) {
    let rect = tab.rect;
    let style = Style::default().fg(Color::Black).bg(palette.search_bg);
    for (y, cols) in tab.visible_matches() {
        if y >= rect.height as usize {
            continue;
        }
        for x in cols {
            if x >= rect.width as usize {
                break;
            }
            let pos = Position::new(rect.x + x as u16, rect.y + y as u16);
            if let Some(dst) = buf.cell_mut(pos) {
                dst.set_style(style);
            }
        }
    }
}

/// How far toward black the image over an unfocused window is darkened
/// from the background.
const DIM_TINT: f32 = 0.35;

/// Whether `popover`, or the shadow it casts, reaches into `rect`.
fn near(popover: Rect, rect: Rect) -> bool {
    let reach = Rect {
        x: popover.x.saturating_sub(2),
        y: popover.y.saturating_sub(1),
        width: popover.width + 4,
        height: popover.height + 2,
    };
    reach.intersects(rect)
}

/// A rule drawn for an image to go over: at rest for a comet to run along,
/// steady for stars to light beside, or blank for a jolt's jagged line or
/// a tide's swelling one.
struct RuleMark {
    /// The columns the rule was drawn in, before and after the tabs.
    cols: [std::ops::Range<u16>; 2],
    /// What the rule's cells hold while nothing is drawn over them.
    symbol: char,
    fg: Color,
    kind: MarkKind,
}

enum MarkKind {
    /// `peak` is the rule's color at the band's center.
    Comet {
        phase: f32,
        lead: u8,
        peak: Color,
    },
    Jolt {
        step: u64,
    },
    Tide {
        at: u64,
    },
    Twinkle {
        step: u64,
    },
}

/// A blocked rule's color between and during jolts: its status color,
/// in the channels the terminal gives it, so cells and image match.
fn steady(color: Color, colors: &palette::TermColors) -> Color {
    let (r, g, b) = colors.rgb(color).unwrap_or((170, 170, 170));
    Color::Rgb(r, g, b)
}

/// Rule brightness marks window focus. With `graphics`, a rule whose tab
/// has an agent state is drawn for an image to go over and returned for
/// it: at rest while shimmering, blank while waiting, steady while
/// blocked and blank as a jolt strikes, and in the done color once
/// finished.
fn render_tab_bar(
    chrome: &Chrome,
    focus: WindowId,
    config: &Config,
    colors: &palette::TermColors,
    buf: &mut Buffer,
    elapsed: Duration,
    graphics: bool,
) -> Option<RuleMark> {
    let bar = chrome.tab_bar;
    if bar.height == 0 || bar.width == 0 {
        return None;
    }
    let palette = &config.palette;
    let bg = palette::default_bg(palette, colors);
    let glyph = config.rule_style.glyph();
    let focused = chrome.window == focus;
    // With dimming on, the shade marks focus, so an unfocused rule keeps
    // its animation.
    let animated = focused || config.dim_unfocused;
    let plain = if focused { palette.text } else { palette.dim };
    let badges_end = chrome.controls.map_or(bar.right(), |c| c.x);
    let mut x = bar.x;
    let mut put = |x: &mut u16, ch: char, style: Style| -> bool {
        if *x >= badges_end {
            return false;
        }
        if let Some(dst) = buf.cell_mut(Position::new(*x, bar.y)) {
            dst.set_char(ch);
            dst.set_style(style);
        }
        *x += 1;
        true
    };
    // The animation and the fill index by bar position so they span the
    // whole width.
    // A done tab is never the focused one, so its rule shows wherever
    // images can.
    let done = graphics && matches!(chrome.rule, Rule::Done { .. });
    let rule_at = |x: u16| -> (char, Style) {
        if !animated && !done {
            return (glyph, Style::default().fg(plain));
        }
        let i = (x - bar.x) as usize;
        let (ch, color) = match chrome.rule {
            Rule::Plain => (glyph, plain),
            Rule::Done { color, .. } if graphics => (glyph, steady(color, colors)),
            Rule::Done { .. } => (glyph, plain),
            Rule::Progress { percent, color } => {
                let filled = (bar.width as usize * percent as usize + 50) / 100;
                if i < filled {
                    ('━', color)
                } else {
                    (glyph, plain)
                }
            }
            Rule::Shimmer {
                color,
                tide: Some(_),
                ..
            } if graphics => (' ', steady(color, colors)),
            Rule::Shimmer { color, .. } if graphics => (glyph, anim::shimmer_rest(color, bg)),
            Rule::Shimmer { phase, color, .. } => (
                glyph,
                anim::shimmer_at(color, bg, i, bar.width as usize, phase),
            ),
            Rule::Breathe { color, jolt } if graphics => (
                if jolt.is_some() { ' ' } else { glyph },
                steady(color, colors),
            ),
            Rule::Breathe { color, .. } => (glyph, anim::breathe(color, elapsed)),
        };
        (ch, Style::default().fg(color))
    };
    // Badges stop where the bar runs out, but the controls still draw.
    let lead_start = x;
    let mut lead_end = x;
    'badges: {
        for _ in 0..2 {
            let (ch, style) = rule_at(x);
            if !put(&mut x, ch, style) {
                break 'badges;
            }
            lead_end = x;
        }
        let marker = Style::default().fg(palette.muted);
        if chrome.more_left && !(put(&mut x, ' ', marker) && put(&mut x, '‹', marker)) {
            break 'badges;
        }
        for badge in &chrome.tabs {
            let i = badge.index;
            let style = if badge.active {
                let color = if focused { palette.text } else { palette.muted };
                Style::default().fg(color)
            } else {
                Style::default().fg(palette.dim)
            };
            for ch in format!(" {}:{}", i, badge.name).chars() {
                if !put(&mut x, ch, style) {
                    break 'badges;
                }
            }
            if badge.yanked && !put(&mut x, '*', style.fg(palette.mark)) {
                break 'badges;
            }
            if let Some(activity) = badge.activity {
                let color = match activity {
                    Activity::Output => palette.muted,
                    Activity::Bell => palette.done,
                };
                if !put(&mut x, ' ', style) || !put(&mut x, '●', style.fg(color)) {
                    break 'badges;
                }
            }
            if let Some(visual) = &badge.agent {
                if !put(&mut x, ' ', style) {
                    break 'badges;
                }
                let status_color = palette.status(visual.status);
                let len = visual.text.chars().count();
                for (j, ch) in visual.text.chars().enumerate() {
                    let color = match visual.anim {
                        Anim::None => status_color,
                        Anim::Shimmer => anim::shimmer(status_color, bg, j, len, elapsed),
                        Anim::Breathe => anim::breathe(status_color, elapsed),
                    };
                    if !put(&mut x, ch, style.fg(color)) {
                        break 'badges;
                    }
                }
            }
            if !put(&mut x, ' ', style) {
                break 'badges;
            }
        }
        if chrome.more_right && put(&mut x, '›', marker) {
            put(&mut x, ' ', marker);
        }
    }
    let indicators_end = x;
    while x < badges_end {
        let (ch, style) = rule_at(x);
        if let Some(dst) = buf.cell_mut(Position::new(x, bar.y)) {
            dst.set_char(ch);
            dst.set_style(style);
        }
        x += 1;
    }
    // So a frozen view isn't mistaken for the live tail.
    if let Some(label) = &chrome.scroll {
        let len = label.chars().count() as u16;
        if badges_end >= bar.x + len && badges_end - len >= indicators_end {
            let style = Style::default()
                .fg(palette.mark)
                .add_modifier(Modifier::REVERSED);
            let start = badges_end - len;
            for (i, ch) in label.chars().enumerate() {
                if let Some(dst) = buf.cell_mut(Position::new(start + i as u16, bar.y)) {
                    dst.set_char(ch);
                    dst.set_style(style);
                }
            }
        }
    }
    // Glyphs any monospace font covers.
    if let Some(controls) = chrome.controls {
        let (rest, bright) = if focused {
            (palette.text, palette.bright)
        } else {
            (palette.dim, palette.muted)
        };
        let toggle = if chrome.maximized { '❐' } else { '□' };
        let glyphs = [
            (' ', Control::Minimize),
            ('−', Control::Minimize),
            (' ', Control::Maximize),
            (toggle, Control::Maximize),
            (' ', Control::Exit),
            ('×', Control::Exit),
        ];
        for (i, (ch, control)) in glyphs.into_iter().enumerate() {
            let color = if chrome.hover == Some(control) {
                bright
            } else {
                rest
            };
            if let Some(dst) = buf.cell_mut(Position::new(controls.x + i as u16, controls.y)) {
                dst.set_char(ch);
                dst.set_style(Style::default().fg(color));
            }
        }
    }
    if !(graphics && (animated || done)) {
        return None;
    }
    let cols = [lead_start..lead_end, indicators_end..badges_end];
    match chrome.rule {
        Rule::Shimmer {
            color,
            tide: Some(at),
            ..
        } => Some(RuleMark {
            cols,
            symbol: ' ',
            fg: steady(color, colors),
            kind: MarkKind::Tide { at },
        }),
        Rule::Shimmer {
            phase, pace, color, ..
        } => Some(RuleMark {
            cols,
            symbol: glyph,
            fg: anim::shimmer_rest(color, bg),
            kind: MarkKind::Comet {
                phase,
                lead: graphics::lead(pace),
                peak: anim::shimmer_peak(color),
            },
        }),
        Rule::Done { color, step } => Some(RuleMark {
            cols,
            symbol: glyph,
            fg: steady(color, colors),
            kind: MarkKind::Twinkle { step },
        }),
        Rule::Breathe {
            color,
            jolt: Some(step),
        } => Some(RuleMark {
            cols,
            symbol: ' ',
            fg: steady(color, colors),
            kind: MarkKind::Jolt { step },
        }),
        _ => None,
    }
}

/// The image for a rule drawn along `bar`, over the columns of `buf` that
/// still hold what the rule put there.
fn rule_image(rule: &RuleMark, bar: Rect, buf: &Buffer) -> Option<Graphic> {
    let mut symbol_buf = [0; 4];
    let symbol: &str = rule.symbol.encode_utf8(&mut symbol_buf);
    let mut runs: Vec<std::ops::Range<u16>> = Vec::new();
    for x in rule.cols.iter().cloned().flatten() {
        let shows = buf.cell(Position::new(x, bar.y)).is_some_and(|cell| {
            cell.symbol() == symbol && cell.fg == rule.fg && cell.modifier.is_empty()
        });
        if !shows {
            continue;
        }
        match runs.last_mut() {
            Some(run) if run.end == x => run.end = x + 1,
            _ => runs.push(x..x + 1),
        }
    }
    if runs.is_empty() {
        return None;
    }
    Some(match rule.kind {
        MarkKind::Comet { phase, lead, peak } => Graphic::Comet(Comet {
            row: bar.y,
            bar: bar.left()..bar.right(),
            runs,
            phase,
            lead,
            color: palette::rgb(peak)?,
        }),
        MarkKind::Jolt { step } => Graphic::Jolt(Jolt {
            row: bar.y,
            runs,
            step,
            color: palette::rgb(rule.fg)?,
        }),
        MarkKind::Tide { at } => Graphic::Tide(Tide {
            row: bar.y,
            start: bar.left(),
            runs,
            at,
            color: palette::rgb(rule.fg)?,
        }),
        MarkKind::Twinkle { step } => Graphic::Twinkle(Twinkle {
            row: bar.y,
            bar: bar.left()..bar.right(),
            runs,
            step,
        }),
    })
}

/// The same keys the prefixed move-tab bindings use.
fn move_repeat_dir(key: KeyEvent) -> Option<Dir> {
    let m = KeyMatch::from_event(key);
    if m.ctrl {
        return None;
    }
    match (m.code, m.shift) {
        (CtKeyCode::Char('H'), _) | (CtKeyCode::Left, true) => Some(Dir::Left),
        (CtKeyCode::Char('J'), _) | (CtKeyCode::Down, true) => Some(Dir::Down),
        (CtKeyCode::Char('K'), _) | (CtKeyCode::Up, true) => Some(Dir::Up),
        (CtKeyCode::Char('L'), _) | (CtKeyCode::Right, true) => Some(Dir::Right),
        _ => None,
    }
}

/// Marks a background tab's output or bell. Returns whether the mark
/// changed.
fn mark_activity(tab: &mut Tab, rang: bool) -> bool {
    if tab.agent.is_some() {
        return false;
    }
    let mark = match (rang, tab.activity) {
        (true, _) => Some(Activity::Bell),
        (false, None) => Some(Activity::Output),
        (false, Some(_)) => None,
    };
    if mark.is_some() && mark != tab.activity {
        tab.activity = mark;
        return true;
    }
    false
}

/// A layout's tree cut down to the windows that exist, its minimized
/// windows likewise, and a focus inside the tree. Windows in neither join
/// the minimized ones. `None` when no window is left.
fn arrange(
    tree: &persist::NodeSnapshot,
    minimized: &[WindowId],
    focus: WindowId,
    windows: &HashMap<WindowId, Window>,
) -> Option<(Node, Vec<WindowId>, WindowId)> {
    let leaves = layout::leaves(&persist::restore_node(tree));
    let mut tree = Some(persist::restore_node(tree));
    for id in leaves {
        if !windows.contains_key(&id) {
            tree = tree.and_then(|t| layout::remove_leaf(t, id));
        }
    }
    let in_tree = tree.as_ref().map(layout::leaves).unwrap_or_default();
    let mut aside: Vec<WindowId> = Vec::new();
    for &id in minimized {
        if windows.contains_key(&id) && !in_tree.contains(&id) && !aside.contains(&id) {
            aside.push(id);
        }
    }
    let mut stray: Vec<WindowId> = windows
        .keys()
        .copied()
        .filter(|id| !in_tree.contains(id) && !aside.contains(id))
        .collect();
    stray.sort();
    aside.extend(stray);
    let tree = match tree {
        Some(tree) => tree,
        None if aside.is_empty() => return None,
        None => Node::Leaf(aside.remove(0)),
    };
    let leaves = layout::leaves(&tree);
    let focus = if leaves.contains(&focus) {
        focus
    } else {
        leaves[0]
    };
    Some((tree, aside, focus))
}

/// The viewport minus the status row.
fn tree_area(area: Rect) -> Rect {
    Rect {
        height: area.height.saturating_sub(1),
        ..area
    }
}

fn spinner_frame() -> char {
    const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    let tick = anim::elapsed().as_millis() / 80;
    FRAMES[tick as usize % FRAMES.len()]
}

fn clock_now() -> String {
    chrono::Local::now().format("%H:%M").to_string()
}

/// The server has no shell to expand `~`.
fn expand_tilde(path: &std::path::Path) -> std::path::PathBuf {
    if let Ok(rest) = path.strip_prefix("~")
        && let Some(home) = std::env::var_os("HOME")
    {
        return std::path::PathBuf::from(home).join(rest);
    }
    path.to_path_buf()
}

fn count(n: usize, unit: &str) -> String {
    let s = if n == 1 { "" } else { "s" };
    format!("{n} {unit}{s}")
}

/// Overlays the last column of a scrolled tab's content.
fn render_scrollbar(
    content: Rect,
    (top, viewport, total): (usize, usize, usize),
    palette: &Palette,
    buf: &mut Buffer,
) {
    if content.width == 0 || content.height == 0 {
        return;
    }
    // Content length counts top-row positions, so the thumb spans the
    // viewport's share of history exactly.
    let mut state = ScrollbarState::new(total.saturating_sub(viewport) + 1)
        .position(top)
        .viewport_content_length(viewport);
    Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .track_style(Style::default().fg(palette.dim).bg(palette.chrome_bg))
        .thumb_style(Style::default().fg(palette.muted).bg(palette.chrome_bg))
        .render(content, buf, &mut state);
}

fn render_bottom(view: &View, palette: &Palette, colors: &palette::TermColors, buf: &mut Buffer) {
    let bar = palette::status_bg(palette, colors);
    if let Some(status) = &view.status {
        render_status(status, palette, bar, view.elapsed, buf);
    }
    if let Some((row, text)) = &view.message {
        render_message(*row, text, palette, bar, buf);
    }
}

fn render_bar(row: Rect, bar: Color, buf: &mut Buffer) {
    let fill = Style::default().bg(bar);
    for x in row.x..row.right() {
        if let Some(dst) = buf.cell_mut(Position::new(x, row.y)) {
            dst.set_char(' ');
            dst.set_style(fill);
        }
    }
}

fn render_message(row: Rect, text: &str, palette: &Palette, bar: Color, buf: &mut Buffer) {
    if row.height == 0 || row.width == 0 {
        return;
    }
    render_bar(row, bar, buf);
    let style = Style::default().bg(bar).fg(palette.muted);
    for (i, ch) in text.chars().enumerate() {
        let x = row.x + 1 + i as u16;
        if x >= row.right() {
            break;
        }
        if let Some(dst) = buf.cell_mut(Position::new(x, row.y)) {
            dst.set_char(ch);
            dst.set_style(style);
        }
    }
}

fn render_status(
    status: &StatusChrome,
    palette: &Palette,
    bar: Color,
    elapsed: Duration,
    buf: &mut Buffer,
) {
    if status.row.height == 0 || status.row.width == 0 {
        return;
    }
    let row = status.row;
    render_bar(row, bar, buf);
    let fill = Style::default().bg(bar);
    let name_style = fill.fg(palette.accent);
    for (i, ch) in format!(" {}", status.name).chars().enumerate() {
        let x = row.x + i as u16;
        if x >= row.right() {
            break;
        }
        if let Some(dst) = buf.cell_mut(Position::new(x, row.y)) {
            dst.set_char(ch);
            dst.set_style(name_style);
        }
    }
    let title_style = fill.fg(palette.muted);
    for title in &status.minimized {
        for (i, ch) in title.name.chars().enumerate() {
            let x = title.span.start + i as u16;
            if x >= title.span.end {
                break;
            }
            if let Some(dst) = buf.cell_mut(Position::new(x, row.y)) {
                dst.set_char(ch);
                dst.set_style(title_style);
            }
        }
    }
    if let Some(x) = status.more_titles
        && let Some(dst) = buf.cell_mut(Position::new(x, row.y))
    {
        dst.set_char('›');
        dst.set_style(title_style);
    }
    if let Some((counts, start)) = &status.summary {
        let mut x = *start;
        for (i, &(state, count)) in counts.iter().enumerate() {
            if i > 0 {
                x += 2;
            }
            let group = summary_group(state, count);
            let len = group.chars().count();
            let color = palette.status(state);
            for (j, ch) in group.chars().enumerate() {
                let fg = match (count, state) {
                    (0, _) => palette.dim,
                    (_, agent::Status::Working | agent::Status::Waiting) => {
                        anim::shimmer(color, bar, j, len, elapsed)
                    }
                    (_, agent::Status::Blocked) => anim::breathe(color, elapsed),
                    _ => color,
                };
                if let Some(dst) = buf.cell_mut(Position::new(x, row.y)) {
                    dst.set_char(ch);
                    dst.set_style(fill.fg(fg));
                }
                x += 1;
            }
        }
    }
    let clock_style = fill.fg(palette.muted);
    if let Some((ind, span)) = &status.indicator {
        let len = span.len();
        for (i, ch) in ind.chars().enumerate() {
            if let Some(dst) = buf.cell_mut(Position::new(span.start + i as u16, row.y)) {
                dst.set_char(ch);
                dst.set_style(clock_style.fg(anim::shimmer(palette.muted, bar, i, len, elapsed)));
            }
        }
    }
    let text = format!("{}  {} ", status.host, status.clock);
    let len = text.chars().count() as u16;
    if row.width >= len {
        let start = row.right() - len;
        for (i, ch) in text.chars().enumerate() {
            if let Some(dst) = buf.cell_mut(Position::new(start + i as u16, row.y)) {
                dst.set_char(ch);
                dst.set_style(clock_style);
            }
        }
    }
}

/// One summary group, e.g. `! 1`.
fn summary_group(state: agent::Status, count: usize) -> String {
    let glyph = match state {
        agent::Status::Working => '⋯',
        agent::Status::Waiting => '◷',
        agent::Status::Blocked => '!',
        agent::Status::Done => '✓',
        agent::Status::Idle => '◇',
    };
    format!("{glyph} {count}")
}

/// The agent summary as drawn, e.g. `⋯ 2  ! 0`.
fn summary_text(counts: &[(agent::Status, usize)]) -> String {
    counts
        .iter()
        .map(|&(state, count)| summary_group(state, count))
        .collect::<Vec<_>>()
        .join("  ")
}

fn render_hints(chrome: &HintChrome, palette: &Palette, buf: &mut Buffer) {
    let rect = chrome.rect;
    if rect.width < 2 || rect.height < 2 {
        return;
    }
    let fill = Style::default().bg(palette.chrome_bg);
    let border = fill.fg(palette.dim);
    for y in rect.top()..rect.bottom() {
        for x in rect.left()..rect.right() {
            let Some(dst) = buf.cell_mut(Position::new(x, y)) else {
                continue;
            };
            let on_top = y == rect.top();
            let on_bottom = y == rect.bottom() - 1;
            let on_left = x == rect.left();
            let on_right = x == rect.right() - 1;
            let ch = match (on_top, on_bottom, on_left, on_right) {
                (true, _, true, _) => '╭',
                (true, _, _, true) => '╮',
                (_, true, true, _) => '╰',
                (_, true, _, true) => '╯',
                (true, ..) | (_, true, ..) => '─',
                (_, _, true, _) | (_, _, _, true) => '│',
                _ => ' ',
            };
            dst.set_char(ch);
            dst.set_style(if ch == ' ' { fill } else { border });
        }
    }
    let keys_style = fill.fg(palette.text);
    let desc_style = fill.fg(palette.muted);
    for (i, (keys, desc)) in chrome.rows.iter().enumerate() {
        let y = rect.y + 1 + i as u16;
        if y >= rect.bottom() - 1 {
            break;
        }
        // Border plus one margin cell on each side.
        let text = format!("{:width$}  {desc}", keys, width = chrome.key_width as usize);
        let styled = keys.chars().count() as u16 + 2;
        for (x, (j, ch)) in (rect.x + 2..rect.right() - 2).zip(text.chars().enumerate()) {
            if let Some(dst) = buf.cell_mut(Position::new(x, y)) {
                dst.set_char(ch);
                dst.set_style(if (j as u16) < styled {
                    keys_style
                } else {
                    desc_style
                });
            }
        }
    }
}

/// The background changes and the text keeps its own color.
fn render_selection(sel: &Selection, content: Rect, palette: &Palette, buf: &mut Buffer) {
    if content.width == 0 || content.height == 0 {
        return;
    }
    let (first, last) = sel.normalized();
    for row in first.1..=last.1.min(content.height - 1) {
        let (from, to) = selection_span(row, first, last);
        for col in from..=to.min(content.width - 1) {
            let pos = Position::new(content.x + col, content.y + row);
            if let Some(dst) = buf.cell_mut(pos) {
                dst.bg = palette.selection_bg;
            }
        }
    }
}

/// The textarea renders separately, over the cleared input area.
fn render_prompt_chrome(chrome: &PromptChrome, palette: &Palette, buf: &mut Buffer) {
    for x in chrome.line.left()..chrome.line.right() {
        if let Some(dst) = buf.cell_mut(Position::new(x, chrome.line.y)) {
            dst.reset();
        }
    }
    for (i, ch) in chrome.label.chars().enumerate() {
        if let Some(dst) = buf.cell_mut(Position::new(chrome.line.x + i as u16, chrome.line.y)) {
            dst.set_char(ch);
        }
    }
    let Some(row) = chrome.suggestion_row else {
        return;
    };
    let style = Style::default().fg(palette.muted).bg(palette.suggestion_bg);
    let mut x = row.x;
    for name in &chrome.suggestions {
        for ch in format!(" {name} ").chars() {
            if x >= row.right() {
                return;
            }
            if let Some(dst) = buf.cell_mut(Position::new(x, row.y)) {
                dst.set_char(ch);
                dst.set_style(style);
            }
            x += 1;
        }
    }
}

/// An unfocused rule's color whatever the focus, since the tab bar's rule
/// marks focus.
fn render_separator(sep: &Separator, color: Color, buf: &mut Buffer) {
    let style = Style::default().fg(color);
    for y in sep.rect.top()..sep.rect.bottom() {
        for x in sep.rect.left()..sep.rect.right() {
            if let Some(dst) = buf.cell_mut(Position::new(x, y)) {
                dst.set_symbol("│");
                dst.set_style(style);
            }
        }
    }
}

/// `None` for keys with no terminal input encoding.
fn map_key(key: KeyEvent) -> Option<(KeyCode, KeyModifiers)> {
    let mut mods = convert_mods(key.modifiers);

    let code = match key.code {
        CtKeyCode::Char(c) => KeyCode::Char(c),
        CtKeyCode::Enter => KeyCode::Enter,
        CtKeyCode::Backspace => KeyCode::Backspace,
        CtKeyCode::Tab => KeyCode::Tab,
        CtKeyCode::BackTab => {
            mods |= KeyModifiers::SHIFT;
            KeyCode::Tab
        }
        CtKeyCode::Esc => KeyCode::Escape,
        CtKeyCode::Left => KeyCode::LeftArrow,
        CtKeyCode::Right => KeyCode::RightArrow,
        CtKeyCode::Up => KeyCode::UpArrow,
        CtKeyCode::Down => KeyCode::DownArrow,
        CtKeyCode::Home => KeyCode::Home,
        CtKeyCode::End => KeyCode::End,
        CtKeyCode::PageUp => KeyCode::PageUp,
        CtKeyCode::PageDown => KeyCode::PageDown,
        CtKeyCode::Insert => KeyCode::Insert,
        CtKeyCode::Delete => KeyCode::Delete,
        CtKeyCode::F(n) => KeyCode::Function(n),
        _ => return None,
    };
    Some((code, mods))
}

fn convert_mods(mods: CtMods) -> KeyModifiers {
    let mut out = KeyModifiers::NONE;
    if mods.contains(CtMods::SHIFT) {
        out |= KeyModifiers::SHIFT;
    }
    if mods.contains(CtMods::CONTROL) {
        out |= KeyModifiers::CTRL;
    }
    if mods.contains(CtMods::ALT) {
        out |= KeyModifiers::ALT;
    }
    if mods.contains(CtMods::SUPER) {
        out |= KeyModifiers::SUPER;
    }
    out
}

pub(crate) fn cell_style(attrs: &CellAttributes) -> Style {
    let mut style = Style::default()
        .fg(cell_color(attrs.foreground()))
        .bg(cell_color(attrs.background()));
    match attrs.intensity() {
        Intensity::Bold => style = style.add_modifier(Modifier::BOLD),
        Intensity::Half => style = style.add_modifier(Modifier::DIM),
        Intensity::Normal => {}
    }
    if attrs.italic() {
        style = style.add_modifier(Modifier::ITALIC);
    }
    // Every underline style draws as the single one ratatui can carry.
    if attrs.underline() != Underline::None {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    let underline = attrs.underline_color();
    if underline != ColorAttribute::Default {
        style = style.underline_color(cell_color(underline));
    }
    if attrs.reverse() {
        style = style.add_modifier(Modifier::REVERSED);
    }
    if attrs.strikethrough() {
        style = style.add_modifier(Modifier::CROSSED_OUT);
    }
    match attrs.blink() {
        Blink::None => {}
        Blink::Slow => style = style.add_modifier(Modifier::SLOW_BLINK),
        Blink::Rapid => style = style.add_modifier(Modifier::RAPID_BLINK),
    }
    if attrs.invisible() {
        style = style.add_modifier(Modifier::HIDDEN);
    }
    style
}

/// Palette resolution is left to the client's terminal so colors follow
/// its theme.
fn cell_color(attr: ColorAttribute) -> Color {
    match attr {
        ColorAttribute::Default => Color::Reset,
        ColorAttribute::PaletteIndex(i) => Color::Indexed(i),
        ColorAttribute::TrueColorWithPaletteFallback(c, _)
        | ColorAttribute::TrueColorWithDefaultFallback(c) => {
            let (r, g, b, _) = c.to_srgb_u8();
            Color::Rgb(r, g, b)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ratatui::buffer::Buffer;
    use ratatui::layout::{Position, Rect};
    use ratatui::style::Color;

    use super::{
        Chrome, Rule, TabBadge, TabDrag, allocate_name_widths, drop_target, moved_index,
        render_tab_bar, rule_image, summary_text, title_widths, truncate_name, visible_run,
    };
    use crate::server::agent::Status;
    use crate::server::config::Config;
    use crate::server::graphics::Graphic;
    use crate::server::palette;

    fn chrome_with(rule: Rule, scroll: Option<String>) -> Chrome {
        Chrome {
            window: 0,
            tab_bar: Rect::new(0, 0, 30, 1),
            tabs: vec![TabBadge {
                index: 0,
                active: true,
                name: "zsh".to_string(),
                yanked: false,
                activity: None,
                agent: None,
                span: 2..9,
            }],
            more_left: false,
            more_right: false,
            scroll,
            rule,
            controls: Some(Rect::new(24, 0, 6, 1)),
            maximized: false,
            hover: None,
        }
    }

    fn shimmering_chrome(scroll: Option<String>) -> Chrome {
        let rule = Rule::Shimmer {
            phase: 0.5,
            pace: 0.5,
            color: Color::Rgb(200, 100, 0),
            tide: None,
        };
        chrome_with(rule, scroll)
    }

    /// The tab bar drawn with images on, and the image its rule takes.
    fn drawn_rule(chrome: &Chrome) -> (Buffer, Option<Graphic>) {
        let config = Config::default();
        let colors = palette::TermColors::default();
        let mut buf = Buffer::empty(chrome.tab_bar);
        let rule = render_tab_bar(chrome, 0, &config, &colors, &mut buf, Duration::ZERO, true);
        let image = rule.and_then(|rule| rule_image(&rule, chrome.tab_bar, &buf));
        (buf, image)
    }

    #[test]
    fn comet_rule_rests_and_runs_only_over_the_rule() {
        let chrome = shimmering_chrome(Some(" scroll ".to_string()));
        let (buf, image) = drawn_rule(&chrome);
        let Some(Graphic::Comet(comet)) = image else {
            panic!("a shimmering rule takes a comet");
        };
        let fg = |x: u16| buf.cell(Position::new(x, 0)).expect("in the bar").fg;
        assert_eq!(fg(0), fg(10), "no band sweeps the rule");
        // The tab's badge, the scroll label, and the controls are left out.
        assert_eq!(comet.runs, vec![0..2, 9..16]);
        assert_eq!(comet.bar, 0..30);
        assert_eq!(comet.color, (200, 100, 0));
        assert_eq!(comet.phase, 0.5);
        assert_eq!(comet.lead, crate::server::graphics::STEPS / 2);
    }

    #[test]
    fn comet_leaves_rule_that_something_was_drawn_over() {
        let config = Config::default();
        let colors = palette::TermColors::default();
        let chrome = shimmering_chrome(None);
        let mut buf = Buffer::empty(chrome.tab_bar);
        let rule = render_tab_bar(&chrome, 0, &config, &colors, &mut buf, Duration::ZERO, true)
            .expect("a shimmering rule takes a comet");
        for x in 12..18 {
            buf.cell_mut(Position::new(x, 0))
                .expect("in the bar")
                .reset();
        }
        let Some(Graphic::Comet(comet)) = rule_image(&rule, chrome.tab_bar, &buf) else {
            panic!("some rule shows");
        };
        assert_eq!(comet.runs, vec![0..2, 9..12, 18..24]);
    }

    #[test]
    fn blocked_rule_is_steady_and_goes_blank_for_a_jolt() {
        let color = Color::Rgb(200, 0, 0);
        let calm = chrome_with(Rule::Breathe { color, jolt: None }, None);
        let (buf, image) = drawn_rule(&calm);
        assert!(image.is_none(), "nothing is drawn between jolts");
        let cell =
            |buf: &Buffer, x: u16| buf.cell(Position::new(x, 0)).expect("in the bar").clone();
        assert_eq!((cell(&buf, 12).symbol(), cell(&buf, 12).fg), ("─", color));

        let struck = chrome_with(
            Rule::Breathe {
                color,
                jolt: Some(7),
            },
            Some(" scroll ".to_string()),
        );
        let (buf, image) = drawn_rule(&struck);
        let Some(Graphic::Jolt(jolt)) = image else {
            panic!("a struck rule takes a jolt");
        };
        assert_eq!(cell(&buf, 12).symbol(), " ");
        assert_eq!(jolt.runs, vec![0..2, 9..16]);
        assert_eq!((jolt.step, jolt.color), (7, (200, 0, 0)));
    }

    #[test]
    fn blocked_rule_breathes_without_images() {
        let config = Config::default();
        let colors = palette::TermColors::default();
        let rule = Rule::Breathe {
            color: Color::Rgb(200, 0, 0),
            jolt: Some(7),
        };
        let chrome = chrome_with(rule, None);
        let mut buf = Buffer::empty(chrome.tab_bar);
        let rule = render_tab_bar(
            &chrome,
            0,
            &config,
            &colors,
            &mut buf,
            Duration::ZERO,
            false,
        );
        assert!(rule.is_none());
        let cell = buf.cell(Position::new(12, 0)).expect("in the bar");
        assert_eq!(cell.symbol(), "─");
        assert_ne!(cell.fg, Color::Rgb(200, 0, 0), "it is mid-breath");
    }

    #[test]
    fn waiting_rule_goes_blank_for_a_tide() {
        let rule = Rule::Shimmer {
            phase: 0.5,
            pace: 0.5,
            color: Color::Rgb(0, 100, 200),
            tide: Some(4200),
        };
        let chrome = chrome_with(rule, Some(" scroll ".to_string()));
        let (buf, image) = drawn_rule(&chrome);
        let Some(Graphic::Tide(tide)) = image else {
            panic!("a waiting rule takes a tide");
        };
        let cell = buf.cell(Position::new(12, 0)).expect("in the bar");
        assert_eq!(cell.symbol(), " ");
        assert_eq!(tide.runs, vec![0..2, 9..16]);
        assert_eq!((tide.start, tide.at, tide.color), (0, 4200, (0, 100, 200)));
    }

    #[test]
    fn waiting_rule_keeps_its_band_without_images() {
        let config = Config::default();
        let colors = palette::TermColors::default();
        let rule = Rule::Shimmer {
            phase: 0.5,
            pace: 0.5,
            color: Color::Rgb(0, 100, 200),
            tide: Some(4200),
        };
        let chrome = chrome_with(rule, None);
        let mut buf = Buffer::empty(chrome.tab_bar);
        let rule = render_tab_bar(
            &chrome,
            0,
            &config,
            &colors,
            &mut buf,
            Duration::ZERO,
            false,
        );
        assert!(rule.is_none());
        let cell = |x: u16| buf.cell(Position::new(x, 0)).expect("in the bar").clone();
        assert_eq!(cell(12).symbol(), "─");
        assert_ne!(
            cell(10).fg,
            cell(15).fg,
            "the band lights the rule's middle"
        );
    }

    #[test]
    fn done_rule_takes_its_color_and_stars_in_any_window() {
        let color = Color::Rgb(0, 200, 100);
        let mut chrome = chrome_with(Rule::Done { color, step: 5 }, Some(" scroll ".to_string()));
        // A done tab is in a window that doesn't have the focus.
        chrome.window = 1;
        let config = Config {
            dim_unfocused: false,
            ..Config::default()
        };
        let colors = palette::TermColors::default();
        let mut buf = Buffer::empty(chrome.tab_bar);
        let rule = render_tab_bar(&chrome, 0, &config, &colors, &mut buf, Duration::ZERO, true)
            .expect("a done rule takes stars");
        let Some(Graphic::Twinkle(twinkle)) = rule_image(&rule, chrome.tab_bar, &buf) else {
            panic!("a done rule takes stars");
        };
        let cell = buf.cell(Position::new(12, 0)).expect("in the bar");
        assert_eq!((cell.symbol(), cell.fg), ("─", color));
        assert_eq!(twinkle.runs, vec![0..2, 9..16]);
        assert_eq!((twinkle.bar, twinkle.step), (0..30, 5));
    }

    #[test]
    fn done_rule_is_plain_without_images() {
        let config = Config::default();
        let colors = palette::TermColors::default();
        let color = Color::Rgb(0, 200, 100);
        let chrome = chrome_with(Rule::Done { color, step: 5 }, None);
        let mut buf = Buffer::empty(chrome.tab_bar);
        let rule = render_tab_bar(
            &chrome,
            0,
            &config,
            &colors,
            &mut buf,
            Duration::ZERO,
            false,
        );
        assert!(rule.is_none());
        let cell = buf.cell(Position::new(12, 0)).expect("in the bar");
        assert_eq!((cell.symbol(), cell.fg), ("─", config.palette.text));
    }

    #[test]
    fn rule_keeps_its_band_without_a_comet() {
        let config = Config::default();
        let colors = palette::TermColors::default();
        let chrome = shimmering_chrome(None);
        let mut buf = Buffer::empty(chrome.tab_bar);
        let rule = render_tab_bar(
            &chrome,
            0,
            &config,
            &colors,
            &mut buf,
            Duration::ZERO,
            false,
        );
        assert!(rule.is_none());
        let fg = |x: u16| buf.cell(Position::new(x, 0)).expect("in the bar").fg;
        assert_ne!(fg(10), fg(15), "the band lights the rule's middle");
    }

    #[test]
    fn titles_that_fit_keep_their_full_names() {
        assert_eq!(title_widths(&[4, 6], 14), (vec![4, 6], 2));
    }

    #[test]
    fn crowded_titles_share_the_room_like_tab_names() {
        // Four cells of gaps leave 16 for names of 4 and 30.
        assert_eq!(title_widths(&[4, 30], 20), (vec![4, 12], 2));
    }

    #[test]
    fn titles_past_their_floors_drop_whole_from_the_right() {
        // Each costs 10 at its floor, and the marker takes 2.
        assert_eq!(title_widths(&[20, 20, 20], 25), (vec![8, 8, 8], 2));
        assert_eq!(title_widths(&[20, 20, 20], 21), (vec![8, 8, 8], 1));
    }

    #[test]
    fn the_agent_summary_pairs_each_glyph_with_its_count() {
        let counts = [
            (Status::Working, 2),
            (Status::Waiting, 1),
            (Status::Blocked, 0),
            (Status::Done, 3),
            (Status::Idle, 4),
        ];
        assert_eq!(summary_text(&counts), "⋯ 2  ◷ 1  ! 0  ✓ 3  ◇ 4");
    }

    /// Widths 6, 12, 6.
    fn spans() -> Vec<(usize, std::ops::Range<u16>)> {
        vec![(0, 2..8), (1, 8..20), (2, 20..26)]
    }

    #[test]
    fn moves_take_the_same_travel_either_way() {
        // A quarter of 6 is 1.5 cells.
        assert_eq!(drop_target(&spans(), 1, 1), None);
        assert_eq!(drop_target(&spans(), 1, 2), Some(2));
        assert_eq!(drop_target(&spans(), 1, -1), None);
        assert_eq!(drop_target(&spans(), 1, -2), Some(0));
    }

    #[test]
    fn a_long_move_passes_several_badges() {
        assert_eq!(drop_target(&spans(), 0, 3), Some(1));
        assert_eq!(drop_target(&spans(), 0, 13), Some(1));
        assert_eq!(drop_target(&spans(), 0, 14), Some(2));
        assert_eq!(drop_target(&spans(), 2, -3), Some(1));
        assert_eq!(drop_target(&spans(), 2, -14), Some(0));
    }

    #[test]
    fn reaching_exactly_a_quarter_in_counts() {
        let spans = vec![(0, 0..4), (1, 4..8)];
        assert_eq!(drop_target(&spans, 0, 0), None);
        assert_eq!(drop_target(&spans, 0, 1), Some(1));
        assert_eq!(drop_target(&spans, 1, -1), Some(0));
    }

    fn drag(index: usize, grab: u16) -> TabDrag {
        TabDrag {
            window: 0,
            index,
            bar: 5,
            spans: spans(),
            grab,
            moved: true,
            target: None,
        }
    }

    #[test]
    fn where_the_tab_was_grabbed_does_not_matter() {
        assert_eq!(drag(1, 8).drop_target(Position::new(10, 5)), Some(2));
        assert_eq!(drag(1, 19).drop_target(Position::new(17, 5)), Some(0));
    }

    #[test]
    fn drift_below_the_bar_keeps_dropping_by_column() {
        assert_eq!(drag(0, 5).drop_target(Position::new(19, 9)), Some(2));
        assert_eq!(drag(0, 5).drop_target(Position::new(19, 10)), None);
        assert_eq!(drag(0, 5).drop_target(Position::new(19, 4)), None);
    }

    #[test]
    fn overshooting_the_tabs_drops_at_the_ends() {
        assert_eq!(drag(1, 14).drop_target(Position::new(0, 5)), Some(0));
        assert_eq!(drag(1, 14).drop_target(Position::new(70, 7)), Some(2));
        assert_eq!(drag(2, 23).drop_target(Position::new(70, 5)), None);
    }

    #[test]
    fn moved_tab_lands_in_place() {
        assert_eq!(moved_index(1, 1, 3), 3);
        assert_eq!(moved_index(3, 3, 0), 0);
    }

    #[test]
    fn tabs_between_shift_toward_the_gap() {
        // 0 1 2 3 with 1 moved to 3: 0 2 3 1.
        assert_eq!([0, 2, 3].map(|i| moved_index(i, 1, 3)), [0, 1, 2]);
        // 0 1 2 3 with 3 moved to 1: 0 3 1 2.
        assert_eq!([0, 1, 2].map(|i| moved_index(i, 3, 1)), [0, 2, 3]);
    }

    #[test]
    fn run_starts_at_first_tab_with_right_marker() {
        // 10 + 10 + `› ` fits in 22; a third tab doesn't.
        assert_eq!(visible_run(&[10, 10, 10, 10], 22, 0, 0), 0..2);
    }

    #[test]
    fn markers_include_their_spacing() {
        assert_eq!(visible_run(&[10, 10, 10, 10], 21, 0, 0), 0..1);
    }

    #[test]
    fn run_shifts_minimally_to_reach_active() {
        // ` ‹` + 10 + 10 + `› ` = 24.
        assert_eq!(visible_run(&[10, 10, 10, 10], 24, 2, 0), 1..3);
    }

    #[test]
    fn run_keeps_its_start_while_active_stays_in_view() {
        assert_eq!(visible_run(&[10, 10, 10, 10, 10], 24, 2, 1), 1..3);
    }

    #[test]
    fn run_jumps_back_to_an_active_tab_left_of_it() {
        assert_eq!(visible_run(&[10, 10, 10, 10], 22, 0, 2), 0..2);
    }

    #[test]
    fn spare_room_at_the_end_reveals_hidden_tabs_on_the_left() {
        // Ending at the last tab needs no `› `, so two tabs plus ` ‹` fit.
        assert_eq!(visible_run(&[10, 10, 10, 10], 22, 3, 3), 2..4);
    }

    #[test]
    fn active_tab_wider_than_the_bar_shows_alone() {
        assert_eq!(visible_run(&[10, 30, 10], 20, 1, 0), 1..2);
    }

    #[test]
    fn names_that_fit_keep_full_length() {
        assert_eq!(allocate_name_widths(&[4, 20, 3], 17), vec![4, 10, 3]);
    }

    #[test]
    fn no_truncation_when_everything_fits() {
        assert_eq!(allocate_name_widths(&[4, 5, 6], 15), vec![4, 5, 6]);
    }

    #[test]
    fn long_names_share_the_budget_evenly() {
        assert_eq!(allocate_name_widths(&[20, 20], 11), vec![6, 5]);
    }

    #[test]
    fn zero_budget_allocates_nothing() {
        assert_eq!(allocate_name_widths(&[5, 5], 0), vec![0, 0]);
    }

    #[test]
    fn truncated_name_ends_in_ellipsis() {
        assert_eq!(truncate_name("long-tab-name", 5), "long…");
    }

    #[test]
    fn fitting_name_is_untouched() {
        assert_eq!(truncate_name("vim", 3), "vim");
        assert_eq!(truncate_name("vim", 10), "vim");
    }

    #[test]
    fn zero_width_name_is_empty() {
        assert_eq!(truncate_name("vim", 0), "");
    }

    #[test]
    fn truncation_counts_chars_not_bytes() {
        assert_eq!(truncate_name("héllo wörld", 6), "héllo…");
    }
}
