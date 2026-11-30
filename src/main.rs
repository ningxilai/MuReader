// SPDX-License-Identifier: AGPL-3.0-only
//! A deliberately small document viewer.
//!
//! This is not a compositor and does not host an editor. It opens one winit
//! window and asks a render worker for pages. There is no Wayland server,
//! XWayland, or IME/workspace machinery. The XDG portal supplies the document;
//! a small data-control client connection is used only when the user copies a
//! text selection.
//!
//! The UI thread never touches MuPDF. The worker owns the `Document`; only
//! finished page bitmaps and plain text-layer data cross the thread boundary.
//!
//! The UI drives two reading models over one shared page-number coordinate:
//! a paged two-page spread and a single-column continuous scroll. The UI sends
//! only the user's `LayoutIntent`; the worker resolves it against the window
//! and reports the effective `Layout` with every rendered strip. Input and
//! geometry follow that reported layout, so they always agree with the bitmap
//! on screen. Scroll mode is a continuous roll and never turns pages from a
//! scroll gesture; spread mode is paged and ignores pixel scrolling.
//!
//! Animation timing lives in [`animation`]: this module samples a timeline and
//! applies the result to geometry, hit-testing, and worker commands. The GPU is
//! a compositor only; it draws the frame it is handed and never owns a clock.

// Keep the document, renderer, input, and progress paths free of unsafe code.
// The platform modules below opt out individually because they wrap FFI.
#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

mod activation;
mod animation;
mod book_color;
mod clipboard;
mod config;
mod css;
mod document;
mod fonts;
mod gpu;
mod keymap;
mod outline_text;
mod palette;
mod pretty_text;
mod progress;
mod sidecar;
mod startup;
mod theme;
mod worker;

use std::collections::VecDeque;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use activation::Activation;
use animation::{ScrollGlide, Spring, Timeline};
use clipboard::{ClipboardHandle, ClipboardNotice};
use config::Config;
use document::{
    scroll_side_margin, Fit, HighlightRect, Layout, LayoutIntent, LinkTarget, OutlineEntry,
    PageBitmap, RenderedLink, RenderedPage, SearchScope, SpreadTurn, TextLayer, TextSelection,
    FONT_SIZE_STEP, MARGIN, MAX_SCALE, MIN_SCALE, ZOOM_IN_FACTOR, ZOOM_OUT_FACTOR,
};
use fontdb::Weight;
use fonts::{EpubFontLoader, FontCatalog};
use gpu::{rgb, DrawList, GpuRenderer, Rect};
use keymap::{Action, Keymap, MenuKeymap, MenuResolution, Resolution};
use outline_text::{TextEngine, TextTarget};
use progress::ProgressStore;
use theme::{rgb8, Theme};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
#[cfg(target_os = "linux")]
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::window::{Window, WindowId};

use worker::{Command, Event as WorkerEvent, WorkerHandle};

const TITLE: &str = "MuReader";
/// The outline takes a bounded share of the window instead of a fixed column.
const OUTLINE_MIN_WIDTH: u32 = 232;
const OUTLINE_MAX_WIDTH: u32 = 360;
const OUTLINE_MIN_CONTENT: u32 = 240;
const OUTLINE_ROW_HEIGHT: u32 = 28;
/// Width of the accent rail on the selected outline row.
const OUTLINE_RAIL_WIDTH: i32 = 3;
/// White wash over the selected row. It brightens the glyphs and the row
/// background together, matching the old baked selection without making the
/// bitmap depend on which row is focused.
const OUTLINE_SELECTION_BRIGHTEN: f32 = 0.10;
/// Rows requested at once when the outline needs a new bitmap window. A tall
/// window also gets enough margin to cover the viewport in a single request.
const OUTLINE_WINDOW_MIN_ROWS: usize = 256;
const MENU_HEADER_HEIGHT: u32 = 40;
const MENU_ROW_HEIGHT: u32 = 32;
const MENU_FOOTER_HEIGHT: u32 = 36;
const MENU_MAX_ROWS: usize = 10;
const MENU_PADDING: u32 = 16;
/// Room for a modifier combination such as `C-=` or `M-w`.
const MENU_KEY_COLUMN: u32 = 72;
/// Spring stiffness for the outline selection. The panel is a texture, so a
/// frame only moves its draw offset; the GPU composites the same bitmap and
/// nothing is re-rendered or re-uploaded. A spring keeps its velocity when the
/// selection changes, so a held key glides instead of restarting a curve.
const OUTLINE_SPRING_OMEGA: f32 = 22.0;
/// Blank space the selection may pull past the first or last row, as a
/// fraction of the panel width. It lifts the focused row away from the edge
/// without turning the panel into a mostly empty column.
const OUTLINE_EDGE_BLANK_RATIO: f32 = 0.618;
/// Height of the central band the focused row moves through, as a fraction of
/// the viewport. The row follows the selection inside this band; the list only
/// scrolls when the row would leave it, so the focus stays put while the text
/// slides underneath. At the list ends the row stays in the edge blank while
/// it is used up, then is released into the band. This mirrors conservative
/// scrolling with a scroll margin.
const OUTLINE_FOCUS_BAND_RATIO: f32 = 0.618;
/// Base wait before previewing a selected outline page, plus a little per row
/// of travel. The delay grows with the jump, and the preview is held back
/// until the outline spring settles, so a held key never queues a page render
/// per row.
const OUTLINE_PREVIEW_DELAY: Duration = Duration::from_millis(180);
const OUTLINE_PREVIEW_PER_ROW: Duration = Duration::from_millis(8);
const OUTLINE_PREVIEW_MAX_DELAY: Duration = Duration::from_millis(400);
/// Re-check interval while the preview is waiting for the spring to settle.
const OUTLINE_PREVIEW_POLL: Duration = Duration::from_millis(40);
/// At an explicit zoom a page bitmap can be large. Skip live previews once it
/// exceeds this many pixels so outline browsing cannot stall the UI on an
/// expensive render/upload.
const OUTLINE_PREVIEW_MAX_PIXELS: u64 = 4_000_000;
/// Fallback for the one-line step, used until the first strip reports the
/// line spacing the document's CSS asks for.
const SCROLL_LINE_PIXELS: f32 = 60.0;
/// A horizontal trackpad swipe in paged mode must travel this many pixels
/// before it turns a page. Vertical wheel and trackpad motion is ignored
/// there: a paged spread has nothing to scroll, so only a deliberate sideways
/// gesture flips a page.
const PAGED_SWIPE_PIXELS: f32 = 24.0;
/// Pause between wheel events that starts a new paged swipe. It keeps the
/// momentum tail of one gesture, or two quick flicks, from turning more than
/// one page.
const PAGED_SWIPE_GAP: Duration = Duration::from_millis(180);
/// How much one axis must dominate the other before wheel motion counts as a
/// horizontal swipe. Diagonal jitter during a vertical gesture stays ignored.
const PAGED_SWIPE_AXIS_RATIO: f32 = 1.5;
/// Peak Gaussian radius of the page-turn cross-fade, in device pixels. The
/// blur follows a `4t(1-t)` envelope, so it is zero at both ends of the turn
/// and reaches this value halfway through.
const CROSSFADE_BLUR_PX: f32 = 1.5;

const PAGE_TEXTURE: u64 = 1;
const OUTLINE_TEXTURE: u64 = 2;
const MENU_TEXTURE: u64 = 3;
const PROMPT_TEXTURE: u64 = 4;
const LOADING_TEXTURE: u64 = 5;

pub enum UserEvent {
    Worker(WorkerEvent),
    Clipboard(ClipboardNotice),
    /// The full system font catalog finished scanning on the loading thread.
    Fonts(Result<Arc<FontCatalog>, String>),
}

enum Prompt {
    None,
    Search(String, SearchScope),
}

#[derive(Clone, Copy)]
struct CommandEntry {
    label: &'static str,
    action: Action,
}

const COMMANDS: &[CommandEntry] = &[
    CommandEntry {
        label: "Next page",
        action: Action::NextPage,
    },
    CommandEntry {
        label: "Previous page",
        action: Action::PrevPage,
    },
    CommandEntry {
        label: "First page",
        action: Action::FirstPage,
    },
    CommandEntry {
        label: "Last page",
        action: Action::LastPage,
    },
    CommandEntry {
        label: "Back",
        action: Action::Back,
    },
    CommandEntry {
        label: "Forward",
        action: Action::Forward,
    },
    CommandEntry {
        label: "Show outline",
        action: Action::Outline,
    },
    CommandEntry {
        label: "Search this page",
        action: Action::SearchPage,
    },
    CommandEntry {
        label: "Search the whole book",
        action: Action::SearchBook,
    },
    CommandEntry {
        label: "Zoom in",
        action: Action::ZoomIn,
    },
    CommandEntry {
        label: "Zoom out",
        action: Action::ZoomOut,
    },
    CommandEntry {
        label: "Increase text size",
        action: Action::FontIncrease,
    },
    CommandEntry {
        label: "Decrease text size",
        action: Action::FontDecrease,
    },
    CommandEntry {
        label: "Reset view",
        action: Action::ResetView,
    },
    CommandEntry {
        label: "Toggle continuous scroll",
        action: Action::ToggleSpread,
    },
    CommandEntry {
        label: "Rotate right",
        action: Action::RotateRight,
    },
    CommandEntry {
        label: "Rotate left",
        action: Action::RotateLeft,
    },
    CommandEntry {
        label: "Copy selection",
        action: Action::Copy,
    },
    CommandEntry {
        label: "Quit",
        action: Action::Quit,
    },
];

/// Keys the panel owns. Bindings containing any of these are hidden from the
/// panel, so a config cannot create a shortcut that the panel would intercept.
const MENU_RESERVED: &[&str] = &[
    "Escape",
    "Enter",
    "Up",
    "Down",
    "PageUp",
    "PageDown",
    "Home",
    "End",
    "Backspace",
    "C-g",
    "q",
];

fn menu_actions() -> Vec<Action> {
    COMMANDS.iter().map(|entry| entry.action).collect()
}

fn command_label(action: Action) -> &'static str {
    COMMANDS
        .iter()
        .find(|entry| entry.action == action)
        .map_or("", |entry| entry.label)
}

fn action_closes_menu(action: Action) -> bool {
    matches!(
        action,
        Action::Outline | Action::SearchPage | Action::SearchBook | Action::Quit
    )
}

/// Modifier keys are delivered as their own press events and are not bindable.
/// They must be ignored rather than treated as a rejected chord.
fn is_modifier_key<S>(key: Key<S>) -> bool {
    matches!(
        key,
        Key::Named(
            NamedKey::Alt
                | NamedKey::AltGraph
                | NamedKey::CapsLock
                | NamedKey::Control
                | NamedKey::Fn
                | NamedKey::FnLock
                | NamedKey::Hyper
                | NamedKey::Meta
                | NamedKey::NumLock
                | NamedKey::ScrollLock
                | NamedKey::Shift
                | NamedKey::Super
                | NamedKey::Symbol
                | NamedKey::SymbolLock
        )
    )
}

/// Display width in roughly 8px units: ASCII occupies one, CJK and other wide
/// characters occupy two. Used only for truncating small UI labels.
fn display_units(ch: char) -> usize {
    if ch.is_ascii() {
        1
    } else {
        2
    }
}

fn truncate_display(text: &str, max_units: usize) -> String {
    if text.chars().map(display_units).sum::<usize>() <= max_units {
        return text.to_string();
    }
    let ellipsis = display_units('…');
    if max_units < ellipsis {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let units = display_units(ch);
        if used + units + ellipsis > max_units {
            break;
        }
        out.push(ch);
        used += units;
    }
    out.push('…');
    out
}

#[allow(clippy::too_many_arguments)]
fn fill_ui_rect(
    pixels: &mut [u32],
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    color: u32,
) {
    let x0 = x.max(0).min(width as i32) as u32;
    let y0 = y.max(0).min(height as i32) as u32;
    let x1 = x.saturating_add(w).clamp(0, width as i32) as u32;
    let y1 = y.saturating_add(h).clamp(0, height as i32) as u32;
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    for row in y0..y1 {
        let start = row as usize * width as usize + x0 as usize;
        pixels[start..start + (x1 - x0) as usize].fill(color);
    }
}

/// The pending shortcut view is a which-key grid: candidates are short, so a
/// second column makes the panel wider rather than taller.
fn menu_pending_columns(viewport_w: u32, count: usize) -> usize {
    if count > 8 && viewport_w >= 720 {
        2
    } else {
        1
    }
}

fn menu_row_count(count: usize, columns: usize) -> usize {
    count.div_ceil(columns.max(1)).max(1)
}

/// Step a list index by `delta`, wrapping around both ends.
fn wrap_index(index: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    (index as isize + delta).rem_euclid(len as isize) as usize
}

/// Step a row offset by `delta` inside `[0, max]`, wrapping at both ends.
fn wrap_scroll(offset: usize, delta: isize, max: usize) -> usize {
    if max == 0 {
        0
    } else {
        (offset as isize + delta).rem_euclid(max as isize + 1) as usize
    }
}

/// How many command rows fit in the panel without hiding it under the window
/// edge. The panel still scrolls when the window is short.
fn menu_visible_rows(viewport_h: u32, count: usize) -> usize {
    let reserved = MENU_HEADER_HEIGHT + MENU_FOOTER_HEIGHT + 8;
    let available = viewport_h.saturating_sub(reserved);
    ((available / MENU_ROW_HEIGHT) as usize).clamp(1, count.max(1))
}

struct CommandMenu {
    selected: usize,
    scroll: usize,
    rows: usize,
    columns: usize,
    /// Last action, echoed in the panel footer and the window title.
    echo: Option<String>,
    dirty: bool,
    bitmap: Option<PageBitmap>,
    revision: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct OutlineRequest {
    width: u32,
    start: usize,
    background: u32,
}

struct PanelBitmap {
    text: String,
    width: u32,
    height: u32,
    revision: u64,
    bitmap: PageBitmap,
}

struct PendingOutlinePreview {
    page: usize,
    at: Instant,
}

struct PendingZoom {
    anchor: (f32, f32),
    screen: (f32, f32),
    expected_scale: f32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnDirection {
    Next,
    Prev,
}

/// Destination history for links and outline jumps. Ordinary page turns do
/// not record entries, so Back returns to the page a jump started from rather
/// than stepping through every page that was read.
#[derive(Default)]
struct NavigationHistory {
    back: Vec<usize>,
    forward: Vec<usize>,
}

impl NavigationHistory {
    const LIMIT: usize = 64;

    fn record(&mut self, page: usize) {
        if self.back.last() == Some(&page) {
            return;
        }
        self.back.push(page);
        if self.back.len() > Self::LIMIT {
            self.back.remove(0);
        }
        self.forward.clear();
    }

    fn go_back(&mut self, current: usize) -> Option<usize> {
        let page = self.back.pop()?;
        self.forward.push(current);
        Some(page)
    }

    fn go_forward(&mut self, current: usize) -> Option<usize> {
        let page = self.forward.pop()?;
        self.back.push(current);
        Some(page)
    }
}

struct SpreadAnimation {
    timeline: Timeline,
    from: f32,
    to: f32,
    /// Width of the destination spread in bitmap pixels. The cross-fade only
    /// runs when it matches the current spread's width.
    to_width: u32,
    /// Bitmap revision the offsets were computed against. A resize can install
    /// a differently scaled strip while the turn is still running.
    page_revision: u64,
    /// Eased progress sampled for this frame, 0 at the old spread and 1 at the
    /// new one. The cross-fade reads the same value the geometry used.
    progress: f32,
    command: TurnDirection,
}

/// Page turn requested by a horizontal paged-mode swipe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PagedSwipeStep {
    Next,
    Prev,
}

/// Horizontal page-turn gesture for paged spreads.
///
/// A paged spread has no vertical scroll, so vertical wheel and trackpad
/// motion is ignored. A sideways swipe is a page flip: it must be clearly
/// horizontal, and one gesture turns exactly one page. `spent` marks the
/// gesture after its turn, so the rest of its momentum cannot flip another
/// page; a pause longer than [`PAGED_SWIPE_GAP`] starts a fresh gesture.
#[derive(Default)]
struct PagedSwipe {
    distance: f32,
    last: Option<Instant>,
    spent: bool,
}

impl PagedSwipe {
    fn reset(&mut self) {
        self.distance = 0.0;
        self.last = None;
        self.spent = false;
    }

    /// Feed one wheel/trackpad delta and return the page turn it completes.
    /// `smooth` marks a discrete wheel notch, which is already deliberate and
    /// therefore turns immediately.
    fn push(&mut self, dx: f32, dy: f32, smooth: bool, now: Instant) -> Option<PagedSwipeStep> {
        let (ax, ay) = (dx.abs(), dy.abs());
        if ay > ax * PAGED_SWIPE_AXIS_RATIO {
            // Clearly vertical: paged mode has nothing to scroll.
            self.reset();
            return None;
        }
        if ax <= ay * PAGED_SWIPE_AXIS_RATIO {
            // Diagonal: wait for a clearer horizontal event instead of
            // spending a page turn on scroll jitter.
            return None;
        }
        if smooth {
            // A wheel notch is a discrete input; do not require a second one
            // or make fast wheel paging wait for a gesture gap.
            self.reset();
            return Some(if dx < 0.0 {
                PagedSwipeStep::Next
            } else {
                PagedSwipeStep::Prev
            });
        }
        if self
            .last
            .is_none_or(|last| now.saturating_duration_since(last) > PAGED_SWIPE_GAP)
        {
            // The previous gesture is over; its leftover distance and spent
            // state must not leak into this one.
            self.reset();
        }
        self.last = Some(now);
        if self.spent {
            return None;
        }
        self.distance += dx;
        if self.distance.abs() < PAGED_SWIPE_PIXELS {
            return None;
        }
        // winit reports content movement: swiping left gives a negative
        // delta and reveals the next page, matching a natural-scrolling
        // trackpad and a page dragged from right to left.
        let step = if self.distance < 0.0 {
            PagedSwipeStep::Next
        } else {
            PagedSwipeStep::Prev
        };
        self.distance = 0.0;
        self.spent = true;
        Some(step)
    }
}

struct App {
    path: PathBuf,
    proxy: EventLoopProxy<UserEvent>,
    worker: Option<WorkerHandle>,
    // Drop order matters: the GPU surface before the window.
    gpu: Option<GpuRenderer>,
    window: Option<Arc<Window>>,
    bitmap: Option<PageBitmap>,
    page_revision: u64,
    text: TextLayer,
    selection: Option<TextSelection>,
    selecting: bool,
    selection_dragged: bool,
    panning: bool,
    cursor: Option<PhysicalPosition<f64>>,
    clipboard: Option<ClipboardHandle>,
    activation: Activation,
    highlights: Vec<HighlightRect>,
    links: Vec<RenderedLink>,
    /// Background sampled once from the first rendered page. The whole book
    /// keeps this single canvas so embedded images and per-page backgrounds
    /// cannot flip the outline tint, gutter, or UI palette mid-book.
    book_background: Option<u32>,
    outline: Vec<OutlineEntry>,
    outline_open: bool,
    outline_selected: usize,
    outline_bitmap: Option<PageBitmap>,
    outline_bitmap_start: usize,
    /// Width and page background baked into the current outline bitmap.
    outline_bitmap_width: u32,
    outline_bitmap_background: u32,
    outline_revision: u64,
    /// The exact outline bitmap request currently in flight.
    outline_requested: Option<OutlineRequest>,
    outline_scroll: f32,
    /// Pending, debounced preview of the outline selection.
    outline_preview: Option<PendingOutlinePreview>,
    /// Page shown before the outline started previewing other entries.
    outline_preview_origin: Option<usize>,
    /// Outline entry that contains the origin page. Selecting it again returns
    /// to that exact page instead of the entry's own first page.
    outline_origin_entry: Option<usize>,
    page: usize,
    pages: Vec<usize>,
    page_widths: Vec<u32>,
    /// The spread reads right to left: the first page sits on the right and
    /// the next spread lies to its left.
    right_to_left: bool,
    spread_gap: u32,
    spread_offset: f32,
    window_index: usize,
    page_count: Option<usize>,
    scale: f32,
    page_fit: Fit,
    font_scale: f32,
    reflowable: bool,
    /// Typical line spacing of the reflowable CSS, in layout points. Feeds
    /// the one-line scroll step.
    line_height: Option<f32>,
    rotation: u16,
    scroll_x: f32,
    scroll_y: f32,
    /// Continuous-scroll position: the page at the top of the viewport and the
    /// number of bitmap pixels scrolled past that page's top edge.
    scroll_anchor: usize,
    scroll_in_page: f32,
    /// Geometry of the installed vertical strip.
    page_offsets: Vec<u32>,
    page_heights: Vec<u32>,
    /// Reading model reported by the last render. This is the model on screen,
    /// so input and geometry always agree with the bitmap.
    layout: Layout,
    /// User preference sent to the worker. The worker resolves it against the
    /// window and reports the effective model in `layout`.
    layout_intent: LayoutIntent,
    /// Set by a manual toggle so the status line reports the model once the
    /// worker has resolved it.
    pending_layout_status: bool,
    /// Set while a strip re-center is in flight so the arriving strip keeps
    /// the visual position instead of jumping to the page start.
    scroll_keep_anchor: bool,
    scroll_recenter_pending: Option<usize>,
    /// Scroll distance requested past the current strip. It is replayed when a
    /// strip with more pages arrives, so fast scrolling is never discarded.
    scroll_pending: f32,
    /// Horizontal swipe state for paged spreads. Vertical wheel and trackpad
    /// motion is ignored there; one sideways gesture turns one page.
    paged_swipe: PagedSwipe,
    /// Last scroll direction: 1 down, -1 up. It decides how much lookahead the
    /// next strip keeps above the anchor.
    scroll_direction: i32,
    modifiers: ModifiersState,
    prompt: Prompt,
    command_menu: Option<CommandMenu>,
    /// Fractional wheel rows accumulated for the command-panel grid, so a
    /// high-resolution touchpad can still step whole rows.
    menu_wheel: f32,
    prompt_bitmap: Option<PanelBitmap>,
    loading_bitmap: Option<PanelBitmap>,
    menu_text: Option<TextEngine>,
    status: Option<String>,
    theme: Theme,
    /// True when the CSS names no colors, so the UI keeps following the
    /// rendered page background instead of pinning a palette.
    follow_document_theme: bool,
    fonts: Arc<FontCatalog>,
    /// Set once the background font scan has produced the catalog the
    /// document should open with.
    fonts_ready: bool,
    /// Guards the single `Command::Open` sent after the fonts are ready.
    open_started: bool,
    keymap: Keymap,
    menu_keys: MenuKeymap,
    menu_entries: Vec<CommandEntry>,
    pending_zooms: VecDeque<PendingZoom>,
    last_requested_scale: f32,
    css: Option<String>,
    /// Whether MuPDF should apply the document's own stylesheet. A sidecar
    /// overlays it unless its first line carries the replacement marker.
    document_css: bool,
    pretty_text: bool,
    page_turn_duration: Duration,
    window_fit_duration: Duration,
    /// Pages advanced by one page-turn in the paged spread. The worker gets
    /// the same value when the document opens, so navigation and the local
    /// slide animation stay in step.
    spread_turn: SpreadTurn,
    pending_viewport: Option<Instant>,
    resize_preview: bool,
    last_viewport_sent: Option<(u32, u32)>,
    pending_turn: Option<TurnDirection>,
    animation: Option<SpreadAnimation>,
    scroll_glide: Option<ScrollGlide>,
    outline_spring: Option<Spring>,
    progress: ProgressStore,
    /// Pages visited by following a link or an outline entry. Normal page
    /// turns do not create history entries; Back/Forward move between
    /// destinations, like a browser's history.
    history: NavigationHistory,
    /// Last page written to the progress file.
    recorded_page: Option<usize>,
    /// Page restored from the progress file, used for the initial status.
    resume_page: Option<usize>,
    /// The window stays hidden until a frame has actually been presented, so
    /// the compositor never shows an uninitialized black surface.
    window_shown: bool,
}

impl App {
    #[allow(clippy::too_many_arguments)]
    fn new(
        path: PathBuf,
        proxy: EventLoopProxy<UserEvent>,
        fonts: Arc<FontCatalog>,
        keymap: Keymap,
        styles: Styles,
        pretty_text: bool,
        page_turn_duration: Duration,
        window_fit_duration: Duration,
        spread_turn: SpreadTurn,
        progress_limit: usize,
    ) -> Self {
        let progress = ProgressStore::load(progress_limit);
        let resume_page = progress.page_for(&path).filter(|&page| page > 1);
        let menu_keys = keymap.menu_keymap(&menu_actions(), MENU_RESERVED);
        let menu_entries: Vec<CommandEntry> = COMMANDS
            .iter()
            .copied()
            .filter(|entry| menu_keys.has_binding(entry.action))
            .collect();
        let Styles {
            css,
            theme,
            follow_document_theme,
            document_css,
            font_family: _,
        } = styles;
        Self {
            path,
            proxy,
            worker: None,
            gpu: None,
            window: None,
            bitmap: None,
            page_revision: 0,
            text: TextLayer::default(),
            selection: None,
            selecting: false,
            selection_dragged: false,
            panning: false,
            cursor: None,
            clipboard: None,
            activation: Activation::from_env(),
            highlights: Vec::new(),
            links: Vec::new(),
            book_background: None,
            outline: Vec::new(),
            outline_open: false,
            outline_selected: 0,
            outline_bitmap: None,
            outline_bitmap_start: 0,
            outline_bitmap_width: 0,
            outline_bitmap_background: 0x00ff_ffff,
            outline_revision: 0,
            outline_requested: None,
            outline_scroll: 0.0,
            outline_preview: None,
            outline_preview_origin: None,
            outline_origin_entry: None,
            page: 1,
            pages: Vec::new(),
            page_widths: Vec::new(),
            right_to_left: false,
            spread_gap: 0,
            spread_offset: 0.0,
            window_index: 0,
            page_count: None,
            scale: 1.0,
            page_fit: Fit::Page,
            font_scale: 1.0,
            reflowable: false,
            line_height: None,
            rotation: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            scroll_anchor: 1,
            scroll_in_page: 0.0,
            page_offsets: Vec::new(),
            page_heights: Vec::new(),
            // Until the first render arrives, page coordinates are the only
            // meaningful reading position, so start on the paged side.
            layout: Layout::Spread,
            layout_intent: LayoutIntent::Auto,
            pending_layout_status: false,
            scroll_keep_anchor: false,
            scroll_recenter_pending: None,
            scroll_pending: 0.0,
            paged_swipe: PagedSwipe::default(),
            scroll_direction: 1,
            modifiers: ModifiersState::empty(),
            prompt: Prompt::None,
            command_menu: None,
            menu_wheel: 0.0,
            prompt_bitmap: None,
            loading_bitmap: None,
            menu_text: None,
            status: None,
            theme,
            follow_document_theme,
            fonts,
            fonts_ready: false,
            open_started: false,
            keymap,
            menu_keys,
            menu_entries,
            pending_zooms: VecDeque::new(),
            last_requested_scale: 1.0,
            css,
            document_css,
            pretty_text,
            page_turn_duration,
            window_fit_duration,
            spread_turn,
            pending_viewport: None,
            resize_preview: false,
            last_viewport_sent: None,
            pending_turn: None,
            animation: None,
            scroll_glide: None,
            outline_spring: None,
            progress,
            history: NavigationHistory::default(),
            recorded_page: None,
            resume_page,
            window_shown: false,
        }
    }

    fn viewport(&self) -> (u32, u32) {
        self.window
            .as_ref()
            .map(|w| {
                let size = w.inner_size();
                (size.width, size.height)
            })
            .unwrap_or((0, 0))
    }

    /// The single canvas color shared by the whole book. Falls back to the
    /// HTML default white until the first page has been sampled.
    fn document_background(&self) -> u32 {
        self.book_background.unwrap_or(0x00ff_ffff)
    }

    fn send(&self, command: Command) {
        if let Some(worker) = self.worker.as_ref() {
            worker.send(command);
        }
    }

    /// Theme colors are baked into the cached panels and into the worker-side
    /// spread gutter, so drop the caches and repaint with the new palette.
    fn invalidate_theme(&mut self) {
        self.prompt_bitmap = None;
        self.loading_bitmap = None;
        self.outline_bitmap = None;
        self.outline_requested = None;
        if let Some(menu) = self.command_menu.as_mut() {
            menu.dirty = true;
        }
        self.send(Command::SetBackground(self.theme.window));
    }

    fn request_redraw(&self) {
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    /// Adopt the full font catalog once the background scan finishes, then
    /// open the document. The loading card is rebuilt so it uses the same
    /// faces as the rest of the UI.
    fn handle_fonts(&mut self, fonts: Result<Arc<FontCatalog>, String>) {
        if self.fonts_ready {
            return;
        }
        match fonts {
            Ok(fonts) => {
                mupdf::set_font_loader(EpubFontLoader::new(fonts.clone()));
                self.fonts = fonts;
            }
            Err(error) => {
                eprintln!("{TITLE}: font scan failed, using bundled fonts: {error}");
            }
        }
        self.fonts_ready = true;
        self.menu_text = None;
        self.loading_bitmap = None;
        self.open_document();
        self.request_redraw();
    }

    /// Send the one `Command::Open` for this window. Called when the window
    /// exists and the full font catalog is available.
    fn open_document(&mut self) {
        if self.open_started || !self.fonts_ready {
            return;
        }
        let Some(worker) = self.worker.as_ref() else {
            return;
        };
        worker.send(Command::Open {
            path: self.path.clone(),
            fonts: self.fonts.clone(),
            css: self.css.clone(),
            document_css: self.document_css,
            pretty: self.pretty_text,
            page: self.resume_page,
            background: self.theme.window,
            layout: self.layout_intent,
            spread_turn: self.spread_turn,
        });
        self.open_started = true;
    }

    fn min_scroll_y(&self) -> f32 {
        let (_, viewport_h) = self.viewport();
        let scale = self.display_scale();
        let page_h = self.bitmap.as_ref().map(|b| b.height as f32).unwrap_or(0.0) * scale;
        ((page_h + MARGIN as f32 * 2.0 - viewport_h as f32) / 2.0 / scale).min(0.0)
    }

    fn max_scroll_y(&self) -> f32 {
        let (_, viewport_h) = self.viewport();
        let scale = self.display_scale();
        let page_h = self.bitmap.as_ref().map(|b| b.height as f32).unwrap_or(0.0) * scale;
        (page_h + MARGIN as f32 * 2.0 - viewport_h as f32).max(0.0) / scale
    }

    fn content_left(&self) -> i32 {
        if self.outline_open {
            (self.outline_width() as i32).min(self.viewport().0 as i32)
        } else {
            0
        }
    }

    /// The outline widens with the window, but never enough to crowd out the
    /// page. This makes opening it on a small window much gentler than the old
    /// fixed 320px column.
    fn outline_width(&self) -> u32 {
        let (viewport_w, _) = self.viewport();
        let preferred = (viewport_w as f32 * 0.15).round() as u32;
        let max_by_content = viewport_w.saturating_sub(OUTLINE_MIN_CONTENT).max(160);
        preferred
            .clamp(OUTLINE_MIN_WIDTH, OUTLINE_MAX_WIDTH)
            .min(max_by_content)
    }

    /// Scale applied to the already-rendered page when the outline covers part
    /// of the window. Rendering stays at the full-window size, so opening and
    /// closing the outline only changes this scale instead of waiting for a
    /// worker re-render.
    fn display_scale(&self) -> f32 {
        if !self.outline_open || self.page_fit != Fit::Page {
            return 1.0;
        }
        let natural = if self.scroll_mode() {
            self.bitmap.as_ref().map_or(0, |bitmap| bitmap.width) as f32
        } else {
            self.visible_width() as f32
        };
        if natural <= 1.0 {
            return 1.0;
        }
        let (viewport_w, _) = self.viewport();
        let content_w = (viewport_w as i32 - self.content_left()).max(1) as f32;
        // Keep the scroll column's side margins even when the outline borrows
        // part of the window; the paged layout may still use the full width.
        let target_w = if self.scroll_mode() {
            let content = content_w.round().max(1.0) as u32;
            content
                .saturating_sub(scroll_side_margin(content).saturating_mul(2))
                .max(1) as f32
        } else {
            content_w
        };
        (target_w / natural).clamp(0.1, 1.0)
    }

    fn visible_page_count(&self) -> usize {
        self.page_widths
            .len()
            .saturating_sub(self.window_index)
            .min(2)
    }

    /// Visual slot at the left edge of the visible spread. Left-to-right
    /// spreads start at the current page; right-to-left spreads put it on the
    /// right, with the next page beside it on the left.
    fn visible_left_slot(&self) -> usize {
        self.visible_left_slot_for(self.window_index)
    }

    fn visible_left_slot_for(&self, index: usize) -> usize {
        spread_left_slot(self.page_widths.len(), index, self.right_to_left)
    }

    fn spread_pages_width(&self) -> u32 {
        let len = self.page_widths.len();
        let slot = self.visible_left_slot();
        let Some(&first) = page_index_for_slot(len, slot, self.right_to_left)
            .and_then(|index| self.page_widths.get(index))
        else {
            return 0;
        };
        if self.visible_page_count() < 2 {
            return first;
        }
        match page_index_for_slot(len, slot + 1, self.right_to_left)
            .and_then(|index| self.page_widths.get(index))
        {
            Some(&second) => first.saturating_add(second),
            None => first,
        }
    }

    fn visible_width(&self) -> u32 {
        let pages = self.spread_pages_width();
        if self.visible_page_count() >= 2 {
            pages.saturating_add(self.spread_gap)
        } else {
            pages
        }
    }

    /// Width of the spread that starts at visual slot `index`, including the
    /// gutter when a second page is visible.
    fn width_for_index(&self, index: usize, visible: usize) -> u32 {
        spread_width_for_index(
            &self.page_widths,
            self.spread_gap,
            index,
            self.right_to_left,
            visible,
        )
    }

    fn offset_for_index(&self, index: usize) -> f32 {
        spread_offset_for(
            &self.page_widths,
            self.spread_gap,
            index,
            self.right_to_left,
        )
    }

    fn normal_offset(&self) -> f32 {
        self.offset_for_index(self.visible_left_slot())
    }

    fn max_scroll_x(&self) -> f32 {
        let (viewport_w, _) = self.viewport();
        let content_w = (viewport_w as i32 - self.content_left()).max(1) as f32;
        let scale = self.display_scale();
        let page_w = if self.scroll_mode() {
            self.bitmap.as_ref().map_or(0, |bitmap| bitmap.width) as f32
        } else {
            self.visible_width() as f32
        } * scale;
        ((page_w - content_w) / 2.0 / scale).max(0.0)
    }

    /// Switch between the paged two-page spread and the single-column
    /// continuous scroll. The worker resolves the preference against the
    /// window, so a narrow window stays on scroll even when the user asks for
    /// a spread. Page numbers stay the shared coordinate, so the current page
    /// is preserved across the switch.
    fn toggle_spread(&mut self) {
        self.finish_animation();
        self.scroll_glide = None;
        self.paged_swipe.reset();
        let reading = self.reading_page();
        let was_scroll = self.scroll_mode();
        self.layout_intent = match self.layout_intent {
            LayoutIntent::Auto => LayoutIntent::Scroll,
            LayoutIntent::Scroll | LayoutIntent::Spread => LayoutIntent::Auto,
        };
        // Leaving scroll for the paged model must use the page at the top of
        // the viewport, not a worker focus page that may not have caught up
        // after scrolling.
        if self.layout_intent == LayoutIntent::Auto && was_scroll && reading != self.page {
            self.goto_page(reading);
        }
        // Auto can only choose a spread in fit-page mode. If the view is
        // zoomed, reset the fit as part of the same command so the toggle is
        // not a no-op and the status reports the final layout, not an
        // intermediate render.
        let reset_fit = self.layout_intent == LayoutIntent::Auto && self.page_fit != Fit::Page;
        if reset_fit {
            self.pending_zooms.clear();
            self.clear_scroll_recenter();
            self.scroll_x = 0.0;
            self.scroll_y = 0.0;
        }
        self.pending_layout_status = true;
        self.send(Command::SetLayoutIntent {
            intent: self.layout_intent,
            reset_fit,
        });
        self.request_redraw();
    }

    fn send_viewport(&mut self) {
        self.pending_viewport = None;
        let (width, height) = self.viewport();
        if width == 0 || height == 0 {
            return;
        }
        // The worker always lays out for the full window. The outline is a
        // display overlay, so opening it never triggers a page re-render and
        // its width change cannot cause a delayed layout hitch.
        let target = (width, height);
        let unchanged = self.last_viewport_sent == Some(target);
        self.last_viewport_sent = Some(target);
        self.send(Command::Viewport(width, height));
        // At an explicit zoom the worker keeps the current bitmap, so no
        // further Page event will clear the preview. Finish it here.
        if resize_preview_done(self.page_fit, unchanged) {
            self.resize_preview = false;
        }
    }

    fn schedule_viewport(&mut self) {
        let delay = if self.window_fit_duration.is_zero() {
            Duration::from_millis(16)
        } else {
            self.window_fit_duration
        };
        self.pending_viewport = Some(Instant::now() + delay);
        self.resize_preview = true;
    }

    /// True when the installed layout is the single-column continuous scroll.
    fn scroll_mode(&self) -> bool {
        self.layout == Layout::Scroll
    }

    /// Page that represents the reading position. Scroll uses the page at the
    /// top of the viewport; paged mode uses the worker's focus page.
    fn reading_page(&self) -> usize {
        if self.scroll_mode() {
            self.scroll_anchor.max(1)
        } else {
            self.page
        }
    }

    /// Persist the document mark and the outline section that contains the
    /// reading page. Outline previews move the worker without committing a
    /// position, so they are skipped.
    ///
    /// The section chain is written deepest first. Updating the ancestors too
    /// means jumping to a chapter resumes where the reader last was anywhere
    /// inside it, not only where its own text ended.
    fn record_reading(&mut self, page: usize) {
        if page == 0 || self.outline_open || self.recorded_page == Some(page) {
            return;
        }
        let page_count = self.page_count.unwrap_or(0);
        let mut sections = Vec::new();
        let mut index = outline_entry_for_page(&self.outline, page);
        while let Some(current) = index {
            sections.push((outline_key(&self.outline, current), page));
            index = outline_parent_index(&self.outline, current);
        }
        self.progress
            .record_position(&self.path, page, page_count, &sections);
        self.recorded_page = Some(page);
    }

    fn scroll_anchor_index(&self) -> usize {
        self.pages
            .iter()
            .position(|&page| page == self.scroll_anchor)
            .or_else(|| self.pages.iter().position(|&page| page == self.page))
            .unwrap_or(0)
    }

    /// Position of the viewport top inside the strip bitmap, in bitmap pixels.
    fn scroll_position(&self) -> f32 {
        self.page_offsets
            .get(self.scroll_anchor_index())
            .copied()
            .unwrap_or(0) as f32
            + self.scroll_in_page
    }

    fn set_scroll_position(&mut self, position: f32) {
        if self.pages.is_empty() || self.page_offsets.is_empty() {
            return;
        }
        let position = position.max(0.0);
        let mut index = 0;
        for (slot, offset) in self.page_offsets.iter().enumerate() {
            if *offset as f32 <= position {
                index = slot;
            } else {
                break;
            }
        }
        self.scroll_anchor = self.pages.get(index).copied().unwrap_or(self.page);
        self.scroll_in_page = position - self.page_offsets.get(index).copied().unwrap_or(0) as f32;
    }

    /// Scroll by device pixels. The position is continuous: when it runs past
    /// the rendered strip the remainder is remembered and replayed as soon as
    /// a strip with more pages arrives, so fast scrolling is never discarded.
    fn scroll_document(&mut self, delta: f32) {
        if !self.scroll_mode() || self.pages.is_empty() {
            return;
        }
        if delta > 0.0 {
            self.scroll_direction = 1;
        } else if delta < 0.0 {
            self.scroll_direction = -1;
        }
        let scale = self.display_scale().max(0.001);
        let position = self.scroll_position() + self.scroll_pending + delta / scale;
        let (_, viewport_h) = self.viewport();
        let view_h = viewport_h as f32 / scale;
        // Clamp the visible position to what is actually rendered, but keep the
        // overshoot as pending input instead of dropping it.
        let strip_bottom = self.page_offsets.last().copied().unwrap_or(0) as f32
            + self.page_heights.last().copied().unwrap_or(0) as f32;
        let clamped = position.clamp(0.0, (strip_bottom - view_h).max(0.0));
        let mut pending = position - clamped;
        // At a real document edge there is no strip that can consume the
        // overshoot; drop it so reversing direction responds immediately.
        let at_end =
            self.pages.last().copied().unwrap_or(0) >= self.page_count.unwrap_or(usize::MAX);
        let at_start = self.pages.first().copied().unwrap_or(1) <= 1;
        if (pending > 0.0 && at_end) || (pending < 0.0 && at_start) {
            pending = 0.0;
            // Nothing can consume the rest of the glide at a document edge.
            self.scroll_glide = None;
        }
        self.scroll_pending = pending;
        self.set_scroll_position(clamped);
        self.maybe_prefetch_scroll();
        let page = self.reading_page();
        if self.recorded_page != Some(page) {
            self.record_reading(page);
            // During a glide this runs once per page, not once per frame: the
            // title only depends on the reading page.
            self.update_title();
        }
        self.request_redraw();
    }

    /// Pages to render above the anchor for the current travel direction.
    fn scroll_before(&self) -> usize {
        if self.scroll_direction < 0 {
            2
        } else {
            1
        }
    }

    /// Ask the worker for a strip around the current anchor. The next `Page`
    /// event keeps the visual position instead of jumping to a page start.
    fn request_scroll_recenter(&mut self, before: usize) {
        let anchor = self.scroll_anchor.max(1);
        self.scroll_recenter_pending = Some(anchor);
        self.scroll_keep_anchor = true;
        self.send(Command::ScrollTo { anchor, before });
    }

    /// Slide the rendered window before the viewport reaches an edge. Doing it
    /// a page early hides render latency so scrolling stays continuous, and
    /// the guard against a non-moving window prevents a request loop when the
    /// strip is already as large as the texture budget allows.
    fn maybe_prefetch_scroll(&mut self) {
        if !self.scroll_mode() || self.pages.len() < 2 {
            return;
        }
        if self.scroll_recenter_pending.is_some() {
            return;
        }
        if !self.pages.contains(&self.scroll_anchor) {
            self.request_scroll_recenter(self.scroll_before());
            return;
        }
        if let Some(before) = scroll_prefetch_before(
            &self.pages,
            self.scroll_anchor,
            self.scroll_direction,
            self.page_count,
        ) {
            self.request_scroll_recenter(before);
        }
    }

    fn clamp_scroll(&mut self) {
        if self.scroll_mode() {
            self.scroll_x = self
                .scroll_x
                .clamp(-self.max_scroll_x(), self.max_scroll_x());
            return;
        }
        self.scroll_y = self
            .scroll_y
            .clamp(self.min_scroll_y(), self.max_scroll_y());
        self.scroll_x = self
            .scroll_x
            .clamp(-self.max_scroll_x(), self.max_scroll_x());
    }

    fn scroll_vertical(&mut self, delta: f32) {
        // Paged mode has no pixel scrolling. Its callers turn pages instead;
        // reaching here means there is no continuous column to move.
        if self.scroll_mode() {
            self.scroll_document(delta);
        }
    }

    fn scroll_horizontal(&mut self, delta: f32) {
        if !self.scroll_mode() {
            return;
        }
        self.scroll_x += delta / self.display_scale();
        self.clamp_scroll();
        self.request_redraw();
    }

    fn scroll_down_screen(&mut self) {
        let (_, viewport_h) = self.viewport();
        if self.scroll_mode() {
            self.scroll_smoothly(viewport_h as f32 * 0.9);
        } else {
            self.scroll_page_step(viewport_h as f32 * 0.9);
        }
    }

    fn scroll_up_screen(&mut self) {
        let (_, viewport_h) = self.viewport();
        if self.scroll_mode() {
            self.scroll_smoothly(-(viewport_h as f32 * 0.9));
        } else {
            self.scroll_page_step(-(viewport_h as f32 * 0.9));
        }
    }

    fn scroll_down_or_next(&mut self) {
        let (_, viewport_h) = self.viewport();
        if self.scroll_mode() {
            self.scroll_smoothly(viewport_h as f32 * 0.9);
        } else {
            self.scroll_page_step(viewport_h as f32 * 0.9);
        }
    }

    fn scroll_up_or_prev(&mut self) {
        let (_, viewport_h) = self.viewport();
        if self.scroll_mode() {
            self.scroll_smoothly(-(viewport_h as f32 * 0.9));
        } else {
            self.scroll_page_step(-(viewport_h as f32 * 0.9));
        }
    }

    fn scroll_line_down(&mut self) {
        let step = self.scroll_line_step();
        if self.scroll_mode() {
            self.scroll_smoothly(step);
        } else {
            self.scroll_page_step(step);
        }
    }

    fn scroll_line_up(&mut self) {
        let step = self.scroll_line_step();
        if self.scroll_mode() {
            self.scroll_smoothly(-step);
        } else {
            self.scroll_page_step(-step);
        }
    }

    /// The height of one line, in device pixels. Follows the line spacing
    /// the reflow layout measures from the document's CSS; falls back to a
    /// fixed default until the first strip reports it.
    fn scroll_line_step(&self) -> f32 {
        self.line_height
            .map(|line_height| (line_height * self.scale * self.display_scale()).clamp(8.0, 256.0))
            .unwrap_or(SCROLL_LINE_PIXELS)
    }

    /// Move the paged model by whole pages. Paged mode fits the page, so
    /// pixel scrolling is disabled there: wheel, key, and screen steps all
    /// become page turns instead of sliding the bitmap.
    fn scroll_page_step(&mut self, delta: f32) {
        if delta > 0.0 {
            self.send(Command::NextPage);
        } else if delta < 0.0 {
            self.send(Command::PrevPage);
        }
    }

    /// Distance the preloaded strip can still scroll in `direction`, in device
    /// pixels. Inertia is only allowed to spend what is already rendered, so
    /// it never runs into a blank edge while waiting for a recenter.
    fn scroll_buffer_remaining(&self, direction: f32) -> f32 {
        if !self.scroll_mode() || self.pages.is_empty() || direction == 0.0 {
            return 0.0;
        }
        let scale = self.display_scale().max(0.001);
        let (_, viewport_h) = self.viewport();
        let view_h = viewport_h as f32 / scale;
        let strip_bottom = self.page_offsets.last().copied().unwrap_or(0) as f32
            + self.page_heights.last().copied().unwrap_or(0) as f32;
        let position = self.scroll_position() + self.scroll_pending;
        let available = if direction > 0.0 {
            (strip_bottom - view_h - position).max(0.0)
        } else {
            position.max(0.0)
        };
        available * scale
    }

    /// Add a step to the continuous scroll glide. Repeated key events extend
    /// the same glide instead of restarting it, so holding an arrow key moves
    /// at a steady pixel rate. CSSOM View's `scroll-behavior: smooth` likewise
    /// lets consecutive scrolls interrupt and retarget the running animation.
    fn scroll_smoothly(&mut self, delta: f32) {
        if !self.scroll_mode() || !delta.is_finite() || delta == 0.0 {
            return;
        }
        match self.scroll_glide.as_mut() {
            Some(glide) => glide.add(delta),
            None => self.scroll_glide = Some(ScrollGlide::new(delta)),
        }
        self.request_redraw();
    }

    /// Advance the smooth scroll by one frame.
    ///
    /// The animation module owns the curve and decides when it is spent; this
    /// method only reports how far the rendered strip can still move and
    /// applies the resulting delta. The bitmap position is relative, so a
    /// prefetched window can recenter underneath the glide without losing the
    /// visual position.
    fn tick_scroll_glide(&mut self) {
        let Some(direction) = self.scroll_glide.as_ref().map(ScrollGlide::direction) else {
            return;
        };
        let (_, viewport_h) = self.viewport();
        let available = self.scroll_buffer_remaining(direction);
        let Some(glide) = self.scroll_glide.as_mut() else {
            return;
        };
        let frame = glide.advance(Instant::now(), available, viewport_h as f32);
        if frame.done {
            self.scroll_glide = None;
        }
        if frame.delta != 0.0 {
            self.scroll_document(frame.delta);
        }
    }

    fn scroll_right_most(&mut self) {
        self.scroll_x = self.max_scroll_x();
        self.request_redraw();
    }

    fn scroll_left_most(&mut self) {
        self.scroll_x = -self.max_scroll_x();
        self.request_redraw();
    }

    /// Scroll offset that follows the selected row.
    ///
    /// A list shorter than the panel is centered as a whole. A taller list
    /// keeps its normal resting position flush with the panel and only pulls
    /// past an edge by a small elastic margin when the first or last row is
    /// focused.
    fn outline_center_scroll(&self) -> f32 {
        let (_, viewport_h) = self.viewport();
        let edge_blank = self.outline_width() as f32 * OUTLINE_EDGE_BLANK_RATIO;
        outline_centered_scroll(
            self.outline.len(),
            self.outline_selected,
            viewport_h,
            OUTLINE_ROW_HEIGHT,
            edge_blank,
        )
    }

    /// Scroll range for manual wheel movement. A tall list rests flush with
    /// the panel at both ends; the selection may pull slightly past them, but
    /// the wheel itself never scrolls into blank space.
    fn outline_scroll_bounds(&self) -> (f32, f32) {
        let (_, viewport_h) = self.viewport();
        outline_scroll_limits(self.outline.len(), viewport_h, OUTLINE_ROW_HEIGHT)
    }

    fn request_outline_window(&mut self, start: usize, count: usize) {
        if !self.outline_open || self.outline.is_empty() {
            return;
        }
        let start = start.min(self.outline.len() - 1);
        let count = count.clamp(1, self.outline.len() - start);
        let request = OutlineRequest {
            width: self.outline_width(),
            start,
            background: self.document_background(),
        };
        if self.outline_requested == Some(request) {
            return;
        }
        self.outline_requested = Some(request);
        self.send(Command::RenderOutline {
            width: request.width,
            row_height: OUTLINE_ROW_HEIGHT,
            start,
            count,
            style: self.theme.outline,
        });
    }

    fn ensure_outline_window(&mut self) {
        if self.outline.is_empty() {
            return;
        }
        let (_, viewport_h) = self.viewport();
        let current_rows = self
            .outline_bitmap
            .as_ref()
            .map(|bitmap| (bitmap.height as usize / OUTLINE_ROW_HEIGHT as usize).max(1))
            .unwrap_or(0);
        let window = outline_window_request(
            self.outline.len(),
            self.outline_scroll,
            viewport_h,
            OUTLINE_ROW_HEIGHT,
            self.outline_bitmap_start,
            current_rows,
        );
        let stale = (self.outline_bitmap.is_some()
            && self.outline_bitmap_width != self.outline_width())
            || self.outline_bitmap_background != self.document_background();
        let (start, count) = match window {
            Some(window) => window,
            // The visible window is already cached, but the panel width or
            // page background changed: re-render the same rows. Selection is
            // a GPU overlay, so moving it never re-renders this texture.
            None if stale => {
                let start = self.outline_bitmap_start.min(self.outline.len() - 1);
                (start, current_rows.max(1))
            }
            None => return,
        };
        self.request_outline_window(start, count);
    }

    /// Follow the selection without recentering it. The focused row moves
    /// through the central band; once it reaches an edge the list scrolls and
    /// the row stays pinned there. At the list ends the row stays in the edge
    /// blank while it is used up, then is released into the band.
    fn follow_outline_selection(&mut self, previous: usize, selected: usize) {
        // Use the spring's destination, not its in-flight position, so a
        // rapid Down/Up sequence behaves like moving a cursor: the view has
        // already committed to its scroll target.
        let basis = self
            .outline_spring
            .as_ref()
            .map_or(self.outline_scroll, |spring| spring.target());
        let (_, viewport_h) = self.viewport();
        let target = outline_follow_scroll(
            self.outline.len(),
            previous,
            selected,
            viewport_h,
            OUTLINE_ROW_HEIGHT,
            self.outline_width() as f32 * OUTLINE_EDGE_BLANK_RATIO,
            basis,
            OUTLINE_FOCUS_BAND_RATIO,
        );
        self.glide_outline_to(target);
    }

    /// Move the panel toward `target`. A destination outside the cached rows
    /// snaps and fetches a new window, so the panel never animates through a
    /// blank texture.
    fn glide_outline_to(&mut self, target: f32) {
        if !self.outline_target_is_cached(target) {
            // A distant jump (Home/End) would animate through rows that are
            // not in the texture. Land on the target and fetch a new window.
            self.outline_spring = None;
            self.outline_scroll = target;
            self.ensure_outline_window();
            self.request_redraw();
            return;
        }
        if let Some(spring) = self.outline_spring.as_mut() {
            // Keep the current position and velocity: repeated key presses
            // extend one motion instead of restarting an ease from zero.
            spring.retarget(target);
        } else if (target - self.outline_scroll).abs() < 0.5 {
            self.outline_scroll = target;
        } else {
            self.outline_spring = Some(Spring::new(
                self.outline_scroll,
                target,
                OUTLINE_SPRING_OMEGA,
            ));
        }
        self.ensure_outline_window();
        self.request_redraw();
    }

    /// Center immediately. Opening the panel and resizing the window should
    /// land on the new geometry without a glide from a stale position.
    fn snap_outline_selection(&mut self) {
        self.outline_spring = None;
        self.outline_scroll = self.outline_center_scroll();
        self.ensure_outline_window();
    }

    /// Whether the current outline texture can cover the rows that `scroll`
    /// would show. Blank space at the ends is intentional, so only the
    /// non-blank part of the viewport has to be inside the texture. Ordinary
    /// arrow moves stay inside the cached margin and glide; Home/End jumps to a
    /// distant row snap instead.
    fn outline_target_is_cached(&self, scroll: f32) -> bool {
        let Some(bitmap) = self.outline_bitmap.as_ref() else {
            return false;
        };
        let (_, viewport_h) = self.viewport();
        let rows = (bitmap.height as usize / OUTLINE_ROW_HEIGHT as usize).max(1);
        outline_window_covers(
            scroll,
            viewport_h,
            self.outline.len(),
            OUTLINE_ROW_HEIGHT,
            self.outline_bitmap_start,
            rows,
        )
    }

    fn tick_outline_spring(&mut self) {
        let Some(spring) = self.outline_spring.as_mut() else {
            return;
        };
        let position = spring.advance(Instant::now());
        let settled = spring.is_settled();
        let target = spring.target();
        self.outline_scroll = if settled { target } else { position };
        if settled {
            self.outline_spring = None;
        }
    }

    fn close_outline(&mut self) {
        self.finish_animation();
        self.outline_spring = None;
        self.outline_preview = None;
        // A preview may still be in flight, so restore the original page even
        // when `self.page` has not caught up yet.
        if let Some(origin) = self.outline_preview_origin.take() {
            self.clear_scroll_recenter();
            self.send(Command::GotoPage(origin));
        }
        self.outline_open = false;
        self.outline_requested = None;
        self.outline_origin_entry = None;
        self.pending_zooms.clear();
        self.last_requested_scale = self.scale;
        self.send_viewport();
        self.update_title();
        self.request_redraw();
    }

    fn select_outline(&mut self, index: usize) {
        if self.outline.is_empty() {
            return;
        }
        let index = index.min(self.outline.len() - 1);
        let rows = index.abs_diff(self.outline_selected).min(64) as u32;
        self.apply_outline_selection(index, rows);
    }

    fn move_outline(&mut self, delta: isize) {
        let len = self.outline.len();
        if len == 0 {
            return;
        }
        let next = wrap_index(self.outline_selected, delta, len);
        if next != self.outline_selected {
            // Wrap at both ends: measure the shorter way round so stepping
            // past the last row to the first (or the reverse) previews as
            // quickly as a single-row move instead of a whole-list jump.
            let diff = next.abs_diff(self.outline_selected);
            let rows = diff.min(len - diff).min(64) as u32;
            self.apply_outline_selection(next, rows);
        }
    }

    fn apply_outline_selection(&mut self, index: usize, rows: u32) {
        let previous = self.outline_selected;
        self.outline_selected = index;
        self.follow_outline_selection(previous, index);
        self.preview_outline_selection(rows);
        self.update_title();
        self.request_redraw();
    }

    /// Resolve the page for an outline entry: the origin page for the entry
    /// the outline opened in, else its remembered section position, else its
    /// own destination.
    fn outline_target(&self, index: usize) -> Option<usize> {
        outline_target_page(
            &self.outline,
            index,
            self.outline_origin_entry,
            self.outline_preview_origin,
            self.outline_section_page(index),
            self.page_count,
        )
    }

    /// Remembered position for one outline section, scaled to the document
    /// length the reader is seeing now.
    fn outline_section_page(&self, index: usize) -> Option<usize> {
        if self.outline.is_empty() {
            return None;
        }
        let key = outline_key(&self.outline, index);
        self.progress
            .section_page(&self.path, &key, self.page_count)
    }

    /// Preview the selected outline target after the selection settles.
    /// Escape restores the page that was visible before the outline opened;
    /// Enter keeps the previewed page. `rows` is the distance the selection
    /// moved, so a single row previews quickly while a PageDown or End jump
    /// gives the eye time to follow the selection before the page changes.
    /// `about_to_wait` also holds this back until the outline spring settles.
    fn preview_outline_selection(&mut self, rows: u32) {
        self.outline_preview = None;
        if self.outline_preview_origin.is_none() {
            return;
        }
        let Some(page) = self.outline_target(self.outline_selected) else {
            return;
        };
        if page == self.reading_page()
            || !outline_preview_allowed(self.page_fit, self.bitmap.as_ref())
        {
            return;
        }
        let delay =
            (OUTLINE_PREVIEW_DELAY + OUTLINE_PREVIEW_PER_ROW * rows).min(OUTLINE_PREVIEW_MAX_DELAY);
        self.outline_preview = Some(PendingOutlinePreview {
            page,
            at: Instant::now() + delay,
        });
    }

    fn activate_outline(&mut self) {
        self.finish_animation();
        self.outline_preview = None;
        let page = self.outline_target(self.outline_selected);
        if let Some(page) = page {
            if let Some(origin) = self.outline_preview_origin.take() {
                if origin != page {
                    self.push_history(origin);
                }
            }
            self.clear_scroll_recenter();
            self.send(Command::GotoPage(page));
            self.close_outline();
        } else {
            self.status = Some("outline entry has no page".to_string());
            self.update_title();
            self.request_redraw();
        }
    }

    fn handle_outline_key(&mut self, event: &winit::event::KeyEvent) -> bool {
        match event.logical_key.as_ref() {
            Key::Named(NamedKey::Escape) => {
                self.close_outline();
                true
            }
            Key::Named(NamedKey::Enter) => {
                self.activate_outline();
                true
            }
            Key::Named(NamedKey::ArrowDown) => {
                self.move_outline(1);
                true
            }
            Key::Named(NamedKey::ArrowUp) => {
                self.move_outline(-1);
                true
            }
            Key::Named(NamedKey::PageDown) => {
                self.move_outline(10);
                true
            }
            Key::Named(NamedKey::PageUp) => {
                self.move_outline(-10);
                true
            }
            Key::Named(NamedKey::Home) => {
                self.select_outline(0);
                true
            }
            Key::Named(NamedKey::End) => {
                self.select_outline(self.outline.len().saturating_sub(1));
                true
            }
            Key::Character(ch) => match ch {
                "o" => {
                    self.close_outline();
                    true
                }
                "q" | "Q" => {
                    self.close_outline();
                    true
                }
                "n" => {
                    self.move_outline(1);
                    true
                }
                "p" => {
                    self.move_outline(-1);
                    true
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn next_page(&mut self) {
        if self.animation.is_some() {
            self.finish_animation();
            return;
        }
        if self.pending_turn.is_some() {
            return;
        }
        if self.scroll_mode() {
            // In scroll mode page keys are explicit page jumps; the scrolling
            // keys move continuously instead.
            let current = self.reading_page();
            let target = self
                .page_count
                .map_or(current + 1, |count| (current + 1).min(count));
            if target != current {
                self.goto_page(target);
            }
            return;
        }
        if self.can_slide(TurnDirection::Next) {
            self.start_slide(TurnDirection::Next);
        } else {
            self.send(Command::NextPage);
        }
    }

    fn prev_page(&mut self) {
        if self.animation.is_some() {
            self.finish_animation();
            return;
        }
        if self.pending_turn.is_some() {
            return;
        }
        if self.scroll_mode() {
            let current = self.reading_page();
            if current > 1 {
                self.goto_page(current - 1);
            }
            return;
        }
        if self.can_slide(TurnDirection::Prev) {
            self.start_slide(TurnDirection::Prev);
        } else {
            self.send(Command::PrevPage);
        }
    }

    fn first_page(&mut self) {
        self.jump_to_edge(Edge::FIRST);
    }

    fn last_page(&mut self) {
        self.jump_to_edge(Edge::LAST);
    }

    /// Shared first/last-page state machine.
    ///
    /// Every outline node exposes a first and a last edge. The reading
    /// position marks the edges it already occupies; a jump to a free edge
    /// lands on it, while a jump to an occupied edge climbs to the parent and
    /// repeats. That single rule covers the middle of a node, its two edges,
    /// and every enclosing node.
    fn jump_to_edge(&mut self, edge: Edge) {
        let page = self.reading_page();
        let visible = self.edge_visible_pages();
        match outline_edge_target(&self.outline, page, self.page_count, edge, visible) {
            Some(target) => self.goto_page(target),
            // Without a known page count the outline cannot bound the last
            // node; keep the worker's document-level command as a fallback.
            None if edge == Edge::LAST && self.page_count.is_none() => {
                self.finish_animation();
                self.pending_turn = None;
                self.clear_scroll_recenter();
                self.send(Command::LastPage);
            }
            // Already on the document edge. Re-send the current page so a turn
            // that `run_action` just landed cannot carry the reader past it.
            None => self.goto_page(page),
        }
    }

    /// Pages the paged layout shows at once. Scroll mode has one reading
    /// position (the page at the top), even when more pages are visible below.
    fn edge_visible_pages(&self) -> usize {
        if self.scroll_mode() {
            1
        } else {
            self.visible_page_count().max(1)
        }
    }

    fn goto_page(&mut self, page: usize) {
        self.finish_animation();
        self.pending_turn = None;
        self.clear_scroll_recenter();
        if self.scroll_mode() {
            let target = self.page_count.map_or(page, |count| page.max(1).min(count));
            self.scroll_to_page_start(target);
        }
        self.send(Command::GotoPage(page));
    }

    /// An explicit destination lands at the top of its page. When the target
    /// is already inside the strip the worker may not re-render, so reset the
    /// scroll anchor and repaint locally.
    fn scroll_to_page_start(&mut self, page: usize) {
        if !self.scroll_mode() || !self.pages.contains(&page) {
            return;
        }
        self.scroll_glide = None;
        self.scroll_anchor = page;
        self.scroll_in_page = 0.0;
        self.scroll_pending = 0.0;
        self.scroll_direction = 1;
        self.record_reading(self.reading_page());
        self.update_title();
        self.request_redraw();
    }

    /// A destination jump always lands at a page boundary, even in scroll
    /// mode, so any in-flight re-center must not preserve the old anchor.
    fn clear_scroll_recenter(&mut self) {
        self.scroll_keep_anchor = false;
        self.scroll_recenter_pending = None;
        self.scroll_pending = 0.0;
        self.scroll_glide = None;
    }

    /// Record a destination jump. Page turns and scrolling do not call this;
    /// only link following and outline activation create history entries.
    fn push_history(&mut self, page: usize) {
        self.history.record(page);
    }

    fn go_back(&mut self) {
        let Some(page) = self.history.go_back(self.reading_page()) else {
            self.status = Some("no previous location".to_string());
            self.update_title();
            self.request_redraw();
            return;
        };
        self.status = Some(format!("back → page {page}"));
        self.goto_page(page);
        self.update_title();
        self.request_redraw();
    }

    fn go_forward(&mut self) {
        let Some(page) = self.history.go_forward(self.reading_page()) else {
            self.status = Some("no forward location".to_string());
            self.update_title();
            self.request_redraw();
            return;
        };
        self.status = Some(format!("forward → page {page}"));
        self.goto_page(page);
        self.update_title();
        self.request_redraw();
    }

    /// The single path for every link: internal links jump to a page and are
    /// recorded in history, external links are handed to the desktop.
    fn follow_link(&mut self, target: Option<LinkTarget>) {
        let Some(target) = target else {
            self.status = Some("link has no destination".to_string());
            self.update_title();
            self.request_redraw();
            return;
        };
        match target {
            LinkTarget::Page(page) => {
                let page = self.page_count.map_or(page, |count| page.min(count));
                let current = self.reading_page();
                if page != current {
                    self.push_history(current);
                    self.goto_page(page);
                }
                self.status = Some(format!("link → page {page}"));
            }
            LinkTarget::Uri(uri) => match open_external(&uri) {
                Ok(()) => self.status = Some(format!("opened {uri}")),
                Err(error) => self.status = Some(error),
            },
        }
        self.update_title();
        self.request_redraw();
    }

    fn zoom_in(&mut self) {
        self.zoom(ZOOM_IN_FACTOR, Command::ZoomIn);
    }

    fn zoom_out(&mut self) {
        self.zoom(ZOOM_OUT_FACTOR, Command::ZoomOut);
    }

    fn font_increase(&mut self) {
        self.change_font_size(FONT_SIZE_STEP);
    }

    fn font_decrease(&mut self) {
        self.change_font_size(1.0 / FONT_SIZE_STEP);
    }

    fn change_font_size(&mut self, factor: f32) {
        if !self.reflowable {
            self.status = Some("text size is only available for reflowable documents".to_string());
            self.update_title();
            return;
        }
        self.finish_animation();
        self.pending_turn = None;
        self.status = None;
        self.scroll_glide = None;
        self.send(Command::FontScale(factor));
    }

    fn reset_view(&mut self) {
        self.finish_animation();
        self.pending_zooms.clear();
        self.clear_scroll_recenter();
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
        // A reset means "fit the page again", so the spread may be eligible
        // after the worker reports the new fit-page scale.
        self.send(Command::FitPage);
    }

    fn zoom(&mut self, factor: f32, command: Command) {
        self.finish_animation();
        self.scroll_glide = None;
        let expected_scale = (self.last_requested_scale * factor).clamp(MIN_SCALE, MAX_SCALE);
        self.last_requested_scale = expected_scale;
        let screen = self.zoom_screen_point();
        if let Some(anchor) = self.page_point_at_screen(screen) {
            self.pending_zooms.push_back(PendingZoom {
                anchor,
                screen,
                expected_scale,
            });
        }
        self.send(command);
    }

    /// Zoom around the pointer when it is over the page, otherwise around the
    /// intersection of the viewport diagonals.
    fn zoom_screen_point(&self) -> (f32, f32) {
        if let Some(cursor) = self.cursor {
            if self.page_coords(cursor).is_some() {
                return (cursor.x as f32, cursor.y as f32);
            }
        }

        let (viewport_w, viewport_h) = self.viewport();
        let content_left = self.content_left();
        let content_w = (viewport_w as i32 - content_left).max(1) as f32;
        (
            content_left as f32 + content_w / 2.0,
            viewport_h as f32 / 2.0,
        )
    }

    /// The normalized page-space point currently under `screen`.
    fn page_point_at_screen(&self, screen: (f32, f32)) -> Option<(f32, f32)> {
        let page = self.bitmap.as_ref()?;
        let scale = self.display_scale();
        let width = if self.scroll_mode() {
            page.width
        } else {
            self.visible_width()
        };
        let height = page.height;
        if width == 0 || height == 0 {
            return None;
        }
        let display_w = width as f32 * scale;
        let display_h = height as f32 * scale;
        // The screen coordinate must be relative to the visible window, not
        // the whole rendered strip. `page_origin()` points at the strip start
        // and therefore still includes the scroll position.
        let window_left = self.page_left_offset(width) as f32 - self.scroll_x * scale;
        let window_top = if self.scroll_mode() {
            -(self.scroll_position() * scale)
        } else {
            self.page_vertical_offset(height) as f32 - self.scroll_y * scale
        };
        Some((
            (screen.0 - window_left) / display_w,
            (screen.1 - window_top) / display_h,
        ))
    }

    /// Move the new bitmap so that a normalized page point sits under the
    /// screen point where the zoom was requested.
    fn place_page_point(&mut self, point: (f32, f32), screen: (f32, f32)) {
        let Some(page) = self.bitmap.as_ref() else {
            return;
        };
        let scale = self.display_scale();
        let width = if self.scroll_mode() {
            page.width
        } else {
            self.visible_width()
        };
        let height = page.height;
        let display_w = width as f32 * scale;
        let display_h = height as f32 * scale;
        let left = self.page_left_offset(width) as f32;
        self.scroll_x = (left + point.0 * display_w - screen.0) / scale;
        if self.scroll_mode() {
            self.set_scroll_position((point.1 * display_h - screen.1) / scale);
        } else {
            let top = self.page_vertical_offset(height) as f32;
            self.scroll_y = (top + point.1 * display_h - screen.1) / scale;
        }
        self.clamp_scroll();
    }

    fn rotate(&mut self, right: bool) {
        self.finish_animation();
        self.clear_scroll_recenter();
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
        self.pending_zooms.clear();
        self.last_requested_scale = self.scale;
        self.send(if right {
            Command::RotateRight
        } else {
            Command::RotateLeft
        });
    }

    fn update_title(&self) {
        let Some(window) = self.window.as_ref() else {
            return;
        };
        let name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string());

        if let Some(menu) = self.command_menu.as_ref() {
            let context = self
                .menu_keys
                .pending_label()
                .map(|prefix| format!(" — {prefix} …"))
                .or_else(|| menu.echo.as_ref().map(|echo| format!(" — {echo}")))
                .unwrap_or_default();
            window.set_title(&format!("{name} — Commands{context}"));
            return;
        }

        match &self.prompt {
            Prompt::Search(input, scope) => {
                let scope = match scope {
                    SearchScope::Page => "Search page",
                    SearchScope::Book => "Search book",
                };
                window.set_title(&format!("{name} — {scope}: {input}"));
                return;
            }
            Prompt::None => {}
        }

        if self.outline_open && !self.outline.is_empty() {
            let index = self.outline_selected.min(self.outline.len() - 1);
            let entry = &self.outline[index];
            let mut title: String = entry.title.chars().take(80).collect();
            if entry.title.chars().count() > 80 {
                title.push('…');
            }
            let page = self
                .outline_target(index)
                .map(|page| format!(" — p. {page}"))
                .unwrap_or_default();
            window.set_title(&format!(
                "{name} — Outline {}/{}{page} — {title}",
                index + 1,
                self.outline.len()
            ));
            return;
        }

        if self.bitmap.is_none() {
            window.set_title(&format!("{name} — loading…"));
            return;
        }

        let page = if self.scroll_mode() {
            match self.page_count {
                Some(total) => format!("{}/{}", self.reading_page(), total),
                None => self.reading_page().to_string(),
            }
        } else {
            let start = self.window_index.min(self.pages.len());
            let visible = &self.pages[start..start + self.visible_page_count()];
            match (visible.first(), visible.last(), self.page_count) {
                (Some(first), Some(last), Some(total)) if first != last => {
                    format!("{first}–{last}/{total}")
                }
                (Some(first), _, Some(total)) => format!("{first}/{total}"),
                (Some(first), Some(last), None) if first != last => {
                    format!("{first}–{last}")
                }
                (Some(first), _, None) => first.to_string(),
                _ => self.page.to_string(),
            }
        };
        let rotation = if self.rotation == 0 {
            String::new()
        } else {
            format!(" — {}°", self.rotation)
        };
        let text = if self.reflowable && (self.font_scale - 1.0).abs() > 1.0e-4 {
            format!(" — text {:.0}%", self.font_scale * 100.0)
        } else {
            String::new()
        };
        let status = self
            .status
            .as_ref()
            .map(|s| format!(" — {s}"))
            .unwrap_or_default();
        window.set_title(&format!(
            "{name} — {page} — {:.0}%{text}{rotation}{status}",
            self.scale * 100.0
        ));
    }

    fn start_search_prompt(&mut self, scope: SearchScope) {
        self.prompt = Prompt::Search(String::new(), scope);
        self.update_title();
        self.request_redraw();
    }

    /// The visible, single-line prompt shown above the page.
    fn prompt_line(&self) -> Option<(String, String)> {
        match &self.prompt {
            Prompt::Search(query, SearchScope::Page) => {
                Some(("Search page: ".to_string(), query.clone()))
            }
            Prompt::Search(query, SearchScope::Book) => {
                Some(("Search book: ".to_string(), query.clone()))
            }
            Prompt::None => None,
        }
    }

    fn ensure_prompt_bitmap(&mut self, viewport: (u32, u32)) {
        let Some((label, value)) = self.prompt_line() else {
            self.prompt_bitmap = None;
            return;
        };
        let panel_w = viewport
            .0
            .saturating_sub(80)
            .clamp(260, 560)
            .min(viewport.0.max(1));
        let panel_h = 44;
        let mut line = format!("{label}{value}");
        if value.is_empty() {
            line.push('_');
        } else {
            line.push('▏');
        }
        let max_chars = (panel_w / 8).max(16) as usize;
        if line.chars().count() > max_chars {
            line = line
                .chars()
                .skip(line.chars().count() - max_chars)
                .collect();
        }
        if let Some(cached) = self.prompt_bitmap.as_ref() {
            if cached.text == line && cached.width == panel_w && cached.height == panel_h {
                return;
            }
        }

        let theme = self.theme;
        let mut pixels = vec![theme.prompt; panel_w as usize * panel_h as usize];
        let border = theme.prompt_border;
        for x in 0..panel_w {
            pixels[x as usize] = border;
            pixels[(panel_h - 1) as usize * panel_w as usize + x as usize] = border;
        }
        if self.menu_text.is_none() {
            self.menu_text = TextEngine::new(self.fonts.clone()).ok();
        }
        if let Some(text) = self.menu_text.as_mut() {
            let mut target = TextTarget::new(&mut pixels, panel_w, panel_h, 0, panel_h);
            text.draw_line(
                &line,
                15.0,
                Weight::NORMAL,
                &mut target,
                16,
                0,
                panel_h,
                rgb8(theme.text),
            );
        }
        let revision = self
            .prompt_bitmap
            .as_ref()
            .map_or(1, |prompt| prompt.revision.wrapping_add(1));
        self.prompt_bitmap = Some(PanelBitmap {
            text: line,
            width: panel_w,
            height: panel_h,
            revision,
            bitmap: PageBitmap {
                width: panel_w,
                height: panel_h,
                pixels,
            },
        });
    }

    /// A centered panel shown until the first page bitmap arrives. It turns
    /// the unavoidable startup wait into an intentional loading state instead
    /// of an empty black window.
    fn ensure_loading_bitmap(&mut self, viewport: (u32, u32)) {
        if self.bitmap.is_some() || self.outline_open {
            self.loading_bitmap = None;
            return;
        }
        let name = self
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string());
        let panel_w = viewport
            .0
            .saturating_sub(96)
            .clamp(280, 560)
            .min(viewport.0.max(1));
        let panel_h = 116.min(viewport.1);
        if panel_w < 220 || panel_h < 72 {
            self.loading_bitmap = None;
            return;
        }
        // Roughly 8px per unit at 16px; CJK glyphs take two units.
        let max_units = (panel_w.saturating_sub(48) / 8).max(8) as usize;
        let line = truncate_display(&name, max_units);
        if let Some(cached) = self.loading_bitmap.as_ref() {
            if cached.text == line && cached.width == panel_w && cached.height == panel_h {
                return;
            }
        }

        let theme = self.theme;
        let background = theme.loading;
        let border = theme.loading_border;
        let mut pixels = vec![background; panel_w as usize * panel_h as usize];
        for x in 0..panel_w {
            pixels[x as usize] = border;
            pixels[(panel_h - 1) as usize * panel_w as usize + x as usize] = border;
        }
        for y in 0..panel_h {
            pixels[y as usize * panel_w as usize] = border;
            pixels[y as usize * panel_w as usize + panel_w as usize - 1] = border;
        }
        // A short accent rail makes the card read as progress rather than a
        // dead black surface.
        for y in 0..3 {
            let row = y as usize * panel_w as usize;
            pixels[row..row + panel_w as usize].fill(theme.accent);
        }

        if self.menu_text.is_none() {
            self.menu_text = TextEngine::new(self.fonts.clone()).ok();
        }
        if let Some(text) = self.menu_text.as_mut() {
            let left = 24;
            let mut target = TextTarget::new(&mut pixels, panel_w, panel_h, 0, panel_h);
            text.draw_line(
                &line,
                16.0,
                Weight::BOLD,
                &mut target,
                left,
                28,
                28,
                rgb8(theme.text_title),
            );
            let mut target = TextTarget::new(&mut pixels, panel_w, panel_h, 0, panel_h);
            text.draw_line(
                "Preparing the first page…",
                13.0,
                Weight::NORMAL,
                &mut target,
                left,
                66,
                24,
                rgb8(theme.text_muted),
            );
        }
        let revision = self
            .loading_bitmap
            .as_ref()
            .map_or(1, |panel| panel.revision.wrapping_add(1));
        self.loading_bitmap = Some(PanelBitmap {
            text: line,
            width: panel_w,
            height: panel_h,
            revision,
            bitmap: PageBitmap {
                width: panel_w,
                height: panel_h,
                pixels,
            },
        });
    }

    fn open_command_menu(&mut self) {
        if self.menu_entries.is_empty() {
            self.status = Some("no commands available".to_string());
            self.update_title();
            return;
        }
        self.finish_animation();
        self.scroll_glide = None;
        self.prompt = Prompt::None;
        self.menu_keys.reset();
        self.command_menu = Some(CommandMenu {
            selected: 0,
            scroll: 0,
            rows: MENU_MAX_ROWS.min(self.menu_entries.len()),
            columns: 1,
            echo: None,
            dirty: true,
            bitmap: None,
            revision: 0,
        });
        self.menu_wheel = 0.0;
        self.keymap.reset();
        self.update_title();
        self.request_redraw();
    }

    fn close_command_menu(&mut self) {
        self.command_menu = None;
        self.menu_wheel = 0.0;
        self.menu_keys.reset();
        // The outline is the mode underneath the command panel. Re-assert its
        // selection frame so closing which-key always returns focus there.
        if self.outline_open {
            self.outline_requested = None;
            self.ensure_outline_window();
        }
        self.update_title();
        self.request_redraw();
    }

    fn move_menu_selection(&mut self, delta: isize) {
        let count = self.menu_entries.len();
        let Some(menu) = self.command_menu.as_ref() else {
            return;
        };
        if count == 0 {
            return;
        }
        let selected = wrap_index(menu.selected, delta, count);
        self.select_menu_index(selected);
    }

    fn select_menu_index(&mut self, index: usize) {
        let Some(menu) = self.command_menu.as_mut() else {
            return;
        };
        menu.selected = index.min(self.menu_entries.len().saturating_sub(1));
        scroll_menu_to_selection(menu, self.menu_entries.len());
        menu.dirty = true;
        self.request_redraw();
    }

    fn scroll_menu_candidates(&mut self, delta: isize) {
        let candidates = self.menu_keys.candidates().len();
        let Some(menu) = self.command_menu.as_mut() else {
            return;
        };
        let total_rows = menu_row_count(candidates, menu.columns.max(1));
        let max_scroll = total_rows.saturating_sub(menu.rows.max(1));
        menu.scroll = wrap_scroll(menu.scroll, delta, max_scroll);
        menu.dirty = true;
        self.request_redraw();
    }

    fn set_menu_scroll(&mut self, scroll: usize) {
        let candidates = self.menu_keys.candidates().len();
        let Some(menu) = self.command_menu.as_mut() else {
            return;
        };
        let total_rows = menu_row_count(candidates, menu.columns.max(1));
        let max_scroll = total_rows.saturating_sub(menu.rows.max(1));
        menu.scroll = scroll.min(max_scroll);
        menu.dirty = true;
        self.request_redraw();
    }

    fn execute_menu_command(&mut self, event_loop: &ActiveEventLoop) {
        let Some(menu) = self.command_menu.as_ref() else {
            return;
        };
        let Some(entry) = self.menu_entries.get(menu.selected) else {
            return;
        };
        let action = entry.action;
        self.run_menu_action(event_loop, action, false);
    }

    fn run_menu_action(&mut self, event_loop: &ActiveEventLoop, action: Action, hydra: bool) {
        if !hydra {
            self.menu_keys.reset();
        }
        let count = self.menu_entries.len();
        if !hydra {
            if let Some(index) = self
                .menu_entries
                .iter()
                .position(|entry| entry.action == action)
            {
                if let Some(menu) = self.command_menu.as_mut() {
                    menu.selected = index;
                    scroll_menu_to_selection(menu, count);
                }
            }
        }
        if action_closes_menu(action) {
            self.close_command_menu();
            self.run_action(event_loop, action);
            return;
        }
        self.run_action(event_loop, action);
        if let Some(menu) = self.command_menu.as_mut() {
            menu.echo = Some(command_label(action).to_string());
            menu.dirty = true;
        }
        self.update_title();
        self.request_redraw();
    }

    fn cancel_menu_pending(&mut self) {
        self.menu_keys.reset();
        let count = self.menu_entries.len();
        if let Some(menu) = self.command_menu.as_mut() {
            scroll_menu_to_selection(menu, count);
            menu.dirty = true;
        }
        self.update_title();
        self.request_redraw();
    }

    fn after_menu_pending_change(&mut self) {
        let pending = self.menu_keys.has_pending();
        let count = self.menu_entries.len();
        if let Some(menu) = self.command_menu.as_mut() {
            if pending {
                menu.scroll = 0;
            } else {
                scroll_menu_to_selection(menu, count);
            }
            menu.dirty = true;
        }
        self.update_title();
        self.request_redraw();
    }

    fn handle_command_menu_key(
        &mut self,
        event_loop: &ActiveEventLoop,
        event: &winit::event::KeyEvent,
    ) {
        let pending = self.menu_keys.has_pending();
        let key = event.logical_key.as_ref();
        let plain_q = !self.modifiers.control_key()
            && !self.modifiers.alt_key()
            && matches!(key, Key::Character(ch) if ch == "q");
        let cancel = matches!(key, Key::Named(NamedKey::Escape))
            || (self.modifiers.control_key()
                && !self.modifiers.alt_key()
                && matches!(key, Key::Character(ch) if ch == "g"));

        // `q` and Escape are panel controls. While a sequence is pending,
        // Escape only drops the prefix; q still closes the whole panel.
        if plain_q || (cancel && !pending) {
            self.close_command_menu();
            return;
        }
        if cancel {
            self.cancel_menu_pending();
            return;
        }

        let rows = self
            .command_menu
            .as_ref()
            .map_or(MENU_MAX_ROWS, |menu| menu.rows.max(1)) as isize;
        match key {
            Key::Named(NamedKey::Backspace) => {
                if pending {
                    self.menu_keys.pop_pending();
                    self.after_menu_pending_change();
                } else {
                    self.close_command_menu();
                }
            }
            Key::Named(NamedKey::Enter) => {
                if !pending {
                    self.execute_menu_command(event_loop);
                }
            }
            Key::Named(NamedKey::ArrowDown) => {
                if pending {
                    self.scroll_menu_candidates(1);
                } else {
                    self.move_menu_selection(1);
                }
            }
            Key::Named(NamedKey::ArrowUp) => {
                if pending {
                    self.scroll_menu_candidates(-1);
                } else {
                    self.move_menu_selection(-1);
                }
            }
            Key::Named(NamedKey::PageDown) => {
                if pending {
                    self.scroll_menu_candidates(rows);
                } else {
                    self.move_menu_selection(rows);
                }
            }
            Key::Named(NamedKey::PageUp) => {
                if pending {
                    self.scroll_menu_candidates(-rows);
                } else {
                    self.move_menu_selection(-rows);
                }
            }
            Key::Named(NamedKey::Home) => {
                if pending {
                    self.set_menu_scroll(0);
                } else {
                    self.select_menu_index(0);
                }
            }
            Key::Named(NamedKey::End) => {
                if pending {
                    self.set_menu_scroll(usize::MAX);
                } else {
                    self.select_menu_index(self.menu_entries.len().saturating_sub(1));
                }
            }
            _ => match self.menu_keys.press(event, self.modifiers) {
                MenuResolution::Action(action) => {
                    // A resolved multi-key binding leaves its prefix armed, so
                    // the action echoes while the next continuation is ready.
                    self.run_menu_action(event_loop, action, pending);
                }
                MenuResolution::Pending => {
                    if let Some(menu) = self.command_menu.as_mut() {
                        menu.scroll = 0;
                        menu.echo = None;
                        menu.dirty = true;
                    }
                    self.update_title();
                    self.request_redraw();
                }
                MenuResolution::Ignored(attempted) => {
                    let message = if attempted.is_empty() {
                        "no command for that key".to_string()
                    } else {
                        format!("no command for {attempted}")
                    };
                    let count = self.menu_entries.len();
                    if let Some(menu) = self.command_menu.as_mut() {
                        menu.echo = Some(message);
                        scroll_menu_to_selection(menu, count);
                        menu.dirty = true;
                    }
                    self.update_title();
                    self.request_redraw();
                }
            },
        }
    }

    fn ensure_command_menu_bitmap(&mut self, viewport: (u32, u32)) {
        let Some(menu) = self.command_menu.as_ref() else {
            return;
        };
        if !menu.dirty {
            return;
        }
        let theme = self.theme;

        let pending = self.menu_keys.pending_label();
        let view: Vec<(String, &'static str)> = if pending.is_some() {
            self.menu_keys
                .candidates()
                .into_iter()
                .map(|candidate| (candidate.key, command_label(candidate.action)))
                .collect()
        } else {
            self.menu_entries
                .iter()
                .map(|entry| {
                    (
                        self.menu_keys
                            .primary_label(entry.action)
                            .unwrap_or_else(|| "—".to_string()),
                        entry.label,
                    )
                })
                .collect()
        };

        let count = view.len();
        let columns = if pending.is_some() {
            menu_pending_columns(viewport.0, count)
        } else {
            1
        };
        let total_rows = menu_row_count(count, columns);
        let rows = menu_visible_rows(viewport.1, total_rows);
        let selected = if pending.is_some() {
            0
        } else {
            menu.selected.min(self.menu_entries.len().saturating_sub(1))
        };
        let echo = menu.echo.clone();
        let max_scroll = total_rows.saturating_sub(rows);
        let scroll = if pending.is_some() {
            menu.scroll.min(max_scroll)
        } else {
            let mut scroll = menu.scroll.min(max_scroll);
            if selected < scroll {
                scroll = selected;
            } else if selected >= scroll + rows {
                scroll = selected + 1 - rows;
            }
            scroll.min(max_scroll)
        };
        // A pending grid needs room for two key chips plus their labels.
        let max_width = if columns == 2 { 760 } else { 560 };
        let width = viewport
            .0
            .saturating_sub(72)
            .clamp(340, max_width)
            .min(viewport.0.max(1));
        let height = MENU_HEADER_HEIGHT + rows as u32 * MENU_ROW_HEIGHT + MENU_FOOTER_HEIGHT;
        let mut pixels = vec![theme.panel; width as usize * height as usize];

        fill_ui_rect(
            &mut pixels,
            width,
            height,
            0,
            0,
            width as i32,
            MENU_HEADER_HEIGHT as i32,
            theme.panel_raised,
        );
        let footer_top = MENU_HEADER_HEIGHT + rows as u32 * MENU_ROW_HEIGHT;
        fill_ui_rect(
            &mut pixels,
            width,
            height,
            0,
            footer_top as i32,
            width as i32,
            MENU_FOOTER_HEIGHT as i32,
            theme.panel_sunken,
        );
        fill_ui_rect(
            &mut pixels,
            width,
            height,
            0,
            MENU_HEADER_HEIGHT as i32 - 1,
            width as i32,
            1,
            theme.separator,
        );
        fill_ui_rect(
            &mut pixels,
            width,
            height,
            0,
            footer_top as i32,
            width as i32,
            1,
            theme.separator,
        );

        // Keep the selected row visibly raised, with a slim accent rail that
        // stops short of the panel edge so it reads as a marker, not a border.
        if pending.is_none() {
            for row in 0..rows {
                if scroll + row != selected {
                    continue;
                }
                let top = MENU_HEADER_HEIGHT as i32 + row as i32 * MENU_ROW_HEIGHT as i32;
                fill_ui_rect(
                    &mut pixels,
                    width,
                    height,
                    8,
                    top + 2,
                    width as i32 - 16,
                    MENU_ROW_HEIGHT as i32 - 4,
                    theme.panel_selected,
                );
                fill_ui_rect(
                    &mut pixels,
                    width,
                    height,
                    8,
                    top + 2,
                    3,
                    MENU_ROW_HEIGHT as i32 - 4,
                    theme.accent,
                );
            }
        }

        if self.menu_text.is_none() {
            self.menu_text = TextEngine::new(self.fonts.clone()).ok();
        }
        if let Some(text) = self.menu_text.as_mut() {
            fill_ui_rect(
                &mut pixels,
                width,
                height,
                MENU_PADDING as i32,
                ((MENU_HEADER_HEIGHT - 18) / 2) as i32,
                3,
                18,
                theme.accent,
            );
            let mut target = TextTarget::new(&mut pixels, width, height, 0, MENU_HEADER_HEIGHT);
            text.draw_line(
                "Commands",
                15.0,
                Weight::BOLD,
                &mut target,
                MENU_PADDING as i32 + 12,
                0,
                MENU_HEADER_HEIGHT,
                rgb8(theme.text_title),
            );

            // The right side of the header shows the pending prefix or the
            // selected index, depending on the mode.
            let hint = match pending.as_deref() {
                Some(prefix) => format!("{prefix}…"),
                None => format!("{} / {}", selected + 1, count.max(1)),
            };
            let hint_units = hint.chars().map(display_units).sum::<usize>().max(1) as i32;
            let hint_x =
                (width as i32 - MENU_PADDING as i32 - hint_units * 7).max(MENU_PADDING as i32);
            let mut target = TextTarget::new(&mut pixels, width, height, 0, MENU_HEADER_HEIGHT);
            text.draw_line(
                &hint,
                12.5,
                Weight::NORMAL,
                &mut target,
                hint_x,
                0,
                MENU_HEADER_HEIGHT,
                rgb8(theme.text_faint),
            );

            let cell_gap = 12i32;
            let cell_w = (width as i32 - 2 * MENU_PADDING as i32 - (columns as i32 - 1) * cell_gap)
                / columns as i32;
            for row in 0..rows {
                let top = MENU_HEADER_HEIGHT as i32 + row as i32 * MENU_ROW_HEIGHT as i32;
                let selected_row = pending.is_none() && scroll + row == selected;
                if !selected_row {
                    fill_ui_rect(
                        &mut pixels,
                        width,
                        height,
                        MENU_PADDING as i32,
                        top + MENU_ROW_HEIGHT as i32 - 1,
                        width as i32 - 2 * MENU_PADDING as i32,
                        1,
                        theme.separator,
                    );
                }
                for col in 0..columns {
                    // Fill the grid column by column so each column reads as a
                    // contiguous slice of the action list, like which-key.
                    let index = col * total_rows + scroll + row;
                    let Some((key_label, label)) = view.get(index) else {
                        continue;
                    };
                    let cell_x = MENU_PADDING as i32 + col as i32 * (cell_w + cell_gap);
                    let chip_x = cell_x + 8;
                    let chip_w = MENU_KEY_COLUMN as i32;
                    let chip_h = 20;
                    let chip_y = top + (MENU_ROW_HEIGHT as i32 - chip_h) / 2;
                    let chip_fill = if selected_row {
                        theme.chip_selected
                    } else {
                        theme.chip
                    };
                    let chip_border = if selected_row {
                        theme.chip_border_selected
                    } else {
                        theme.chip_border
                    };
                    fill_ui_rect(
                        &mut pixels,
                        width,
                        height,
                        chip_x,
                        chip_y,
                        chip_w,
                        chip_h,
                        chip_fill,
                    );
                    fill_ui_rect(
                        &mut pixels,
                        width,
                        height,
                        chip_x,
                        chip_y,
                        chip_w,
                        1,
                        chip_border,
                    );
                    fill_ui_rect(
                        &mut pixels,
                        width,
                        height,
                        chip_x,
                        chip_y + chip_h - 1,
                        chip_w,
                        1,
                        chip_border,
                    );
                    fill_ui_rect(
                        &mut pixels,
                        width,
                        height,
                        chip_x,
                        chip_y,
                        1,
                        chip_h,
                        chip_border,
                    );
                    fill_ui_rect(
                        &mut pixels,
                        width,
                        height,
                        chip_x + chip_w - 1,
                        chip_y,
                        1,
                        chip_h,
                        chip_border,
                    );

                    let key_color = rgb8(if selected_row {
                        theme.key_text_selected
                    } else {
                        theme.key_text
                    });
                    let mut target =
                        TextTarget::new(&mut pixels, width, height, top, MENU_ROW_HEIGHT);
                    text.draw_line(
                        key_label,
                        12.5,
                        Weight::BOLD,
                        &mut target,
                        chip_x + 9,
                        top,
                        MENU_ROW_HEIGHT,
                        key_color,
                    );

                    let label_x = chip_x + chip_w + 14;
                    let label_right = cell_x + cell_w - 4;
                    let max_units = ((label_right - label_x).max(24) / 7) as usize;
                    let label = truncate_display(label, max_units.max(4));
                    let (color, weight) = if selected_row {
                        (rgb8(theme.text_selected), Weight::BOLD)
                    } else {
                        (rgb8(theme.text_secondary), Weight::NORMAL)
                    };
                    let mut target =
                        TextTarget::new(&mut pixels, width, height, top, MENU_ROW_HEIGHT);
                    text.draw_line(
                        &label,
                        14.0,
                        weight,
                        &mut target,
                        label_x,
                        top,
                        MENU_ROW_HEIGHT,
                        color,
                    );
                }
            }

            if total_rows > rows {
                let track_x = width as i32 - 7;
                let track_y = MENU_HEADER_HEIGHT as i32 + 6;
                let track_h = (rows as i32 * MENU_ROW_HEIGHT as i32 - 12).max(1);
                fill_ui_rect(
                    &mut pixels,
                    width,
                    height,
                    track_x,
                    track_y,
                    3,
                    track_h,
                    theme.scrollbar_track,
                );
                let thumb_h = ((rows as f32 / total_rows as f32) * track_h as f32)
                    .max(20.0)
                    .min(track_h as f32) as i32;
                let frac = scroll as f32 / total_rows.saturating_sub(rows).max(1) as f32;
                let thumb_y = track_y + ((track_h - thumb_h) as f32 * frac) as i32;
                fill_ui_rect(
                    &mut pixels,
                    width,
                    height,
                    track_x,
                    thumb_y,
                    3,
                    thumb_h,
                    theme.scrollbar_thumb,
                );
            }

            let footer = if pending.is_some() {
                match echo.as_ref() {
                    Some(echo) => format!("→ {echo} · Backspace · Esc cancel"),
                    None => {
                        let hidden = total_rows.saturating_sub(rows);
                        if hidden > 0 {
                            format!(
                                "Backspace · Esc cancel · {} matches · {hidden} more rows",
                                count
                            )
                        } else {
                            format!("Backspace · Esc cancel · {} matches", count)
                        }
                    }
                }
            } else {
                echo.as_ref().map_or_else(
                    || "Type a shortcut · ↑↓ move · Enter run".to_string(),
                    |echo| format!("→ {echo}"),
                )
            };
            let footer_color = rgb8(if pending.is_none() && echo.is_some() {
                theme.footer_echo
            } else {
                theme.footer_text
            });
            let mut target = TextTarget::new(
                &mut pixels,
                width,
                height,
                footer_top as i32,
                MENU_FOOTER_HEIGHT,
            );
            text.draw_line(
                &footer,
                12.5,
                Weight::NORMAL,
                &mut target,
                MENU_PADDING as i32,
                footer_top as i32,
                MENU_FOOTER_HEIGHT,
                footer_color,
            );
        }

        // A single-pixel frame keeps the panel readable over a white page
        // without the heavy double border of the old design.
        let border = theme.panel_border;
        for x in 0..width {
            pixels[x as usize] = border;
            pixels[(height - 1) as usize * width as usize + x as usize] = border;
        }
        for y in 0..height {
            pixels[y as usize * width as usize] = border;
            pixels[y as usize * width as usize + width as usize - 1] = border;
        }

        let Some(menu) = self.command_menu.as_mut() else {
            return;
        };
        menu.rows = rows;
        menu.scroll = scroll;
        menu.columns = columns;
        menu.revision = menu.revision.wrapping_add(1);
        menu.bitmap = Some(PageBitmap {
            width,
            height,
            pixels,
        });
        menu.dirty = false;
    }

    fn command_menu_position(&self, viewport: (u32, u32)) -> Option<(i32, i32)> {
        let panel = self.command_menu.as_ref()?.bitmap.as_ref()?;
        Some((
            ((viewport.0 as i32 - panel.width as i32) / 2).max(0),
            (viewport.1 as i32 - panel.height as i32 - 48).max(0),
        ))
    }

    fn open_outline(&mut self) {
        self.finish_animation();
        self.scroll_glide = None;
        if self.outline.is_empty() {
            self.status = Some("this document has no outline".to_string());
            self.update_title();
            return;
        }
        self.outline_preview = None;
        self.outline_requested = None;
        // Remember where the reader was so Escape can undo live previews.
        if self.outline_preview_origin.is_none() {
            self.outline_preview_origin = Some(self.reading_page());
        }
        // Select the chapter that contains the current page and remember it,
        // so focusing another chapter and coming back returns to this page.
        let origin_page = self
            .outline_preview_origin
            .unwrap_or_else(|| self.reading_page());
        self.outline_origin_entry = outline_entry_for_page(&self.outline, origin_page);
        self.outline_selected = outline_selection_for_page(&self.outline, origin_page);
        self.outline_open = true;
        self.pending_zooms.clear();
        self.last_requested_scale = self.scale;
        // Opening the panel narrows only the displayed content; the worker
        // keeps the full-window viewport, so an active spread stays active and
        // no page re-render is queued.
        self.send_viewport();
        self.snap_outline_selection();
        self.update_title();
        self.request_redraw();
    }

    fn cancel_prompt(&mut self) {
        self.prompt = Prompt::None;
        self.update_title();
        self.request_redraw();
    }

    fn commit_prompt(&mut self) {
        match std::mem::replace(&mut self.prompt, Prompt::None) {
            Prompt::Search(query, scope) => {
                if !query.is_empty() {
                    self.finish_animation();
                    // The worker searches from its focus page. In scroll mode
                    // the reading page is the top of the viewport, which can
                    // briefly differ from the focus page.
                    let reading = self.reading_page();
                    if reading != self.page {
                        self.goto_page(reading);
                    }
                    self.status = Some(match scope {
                        SearchScope::Page => "searching this page…".to_string(),
                        SearchScope::Book => "searching the whole book…".to_string(),
                    });
                    self.send(Command::Search { query, scope });
                }
            }
            Prompt::None => {}
        }
        self.update_title();
        self.request_redraw();
    }

    /// Append committed IME text to the active prompt. The command menu is
    /// shortcut-driven, so committed text is ignored there.
    fn commit_text(&mut self, text: &str) {
        let text: String = text.chars().filter(|ch| !ch.is_control()).collect();
        if text.is_empty() {
            return;
        }
        if self.command_menu.is_some() {
            return;
        }
        match &mut self.prompt {
            Prompt::Search(input, _) => input.push_str(&text),
            Prompt::None => return,
        }
        self.update_title();
        self.request_redraw();
    }

    fn handle_prompt_key(&mut self, event: &winit::event::KeyEvent) {
        if self.modifiers.control_key()
            && matches!(event.logical_key.as_ref(), Key::Character(ch) if ch == "g")
        {
            self.cancel_prompt();
            return;
        }
        if self.modifiers.control_key() || self.modifiers.alt_key() {
            return;
        }

        match event.logical_key.as_ref() {
            Key::Named(NamedKey::Escape) => self.cancel_prompt(),
            Key::Named(NamedKey::Enter) => self.commit_prompt(),
            Key::Named(NamedKey::Space) => {
                if let Prompt::Search(input, _) = &mut self.prompt {
                    input.push(' ');
                    self.update_title();
                    self.request_redraw();
                }
            }
            Key::Named(NamedKey::Backspace) => match &mut self.prompt {
                Prompt::Search(input, _) => {
                    input.pop();
                    self.update_title();
                    self.request_redraw();
                }
                Prompt::None => {}
            },
            Key::Character(ch) => match &mut self.prompt {
                Prompt::Search(input, _) => {
                    for c in ch.chars() {
                        if !c.is_control() {
                            input.push(c);
                        }
                    }
                    self.update_title();
                    self.request_redraw();
                }
                Prompt::None => {}
            },
            _ => {}
        }
    }

    fn handle_key(&mut self, event_loop: &ActiveEventLoop, event: winit::event::KeyEvent) {
        if event.state != ElementState::Pressed {
            return;
        }
        // A modifier press is its own event. It can never be bound, so it must
        // not break a pending multi-key sequence or produce an error echo.
        if is_modifier_key(event.logical_key.as_ref()) {
            return;
        }

        if self.command_menu.is_some() {
            self.keymap.reset();
            self.handle_command_menu_key(event_loop, &event);
            return;
        }

        if !matches!(self.prompt, Prompt::None) {
            self.keymap.reset();
            self.handle_prompt_key(&event);
            return;
        }

        if matches!(event.logical_key.as_ref(), Key::Character(ch) if ch == ":") {
            self.open_command_menu();
            return;
        }

        if self.outline_open {
            if self.handle_outline_key(&event) {
                self.keymap.reset();
                return;
            }
            self.keymap.reset();
        }

        if let Resolution::Action(action) = self.keymap.handle(&event, self.modifiers) {
            self.run_action(event_loop, action);
        }
    }

    fn run_action(&mut self, event_loop: &ActiveEventLoop, action: Action) {
        if action != Action::Quit {
            self.finish_animation();
        }
        match action {
            Action::Quit => event_loop.exit(),
            Action::NextPage => self.next_page(),
            Action::PrevPage => self.prev_page(),
            Action::FirstPage => self.first_page(),
            Action::LastPage => self.last_page(),
            Action::ScrollDown => self.scroll_down_or_next(),
            Action::ScrollUp => self.scroll_up_or_prev(),
            Action::ScrollLineDown => self.scroll_line_down(),
            Action::ScrollLineUp => self.scroll_line_up(),
            Action::ScrollDownScreen => self.scroll_down_screen(),
            Action::ScrollUpScreen => self.scroll_up_screen(),
            Action::ScrollLeft => self.scroll_horizontal(-60.0),
            Action::ScrollRight => self.scroll_horizontal(60.0),
            Action::ScrollLeftMost => self.scroll_left_most(),
            Action::ScrollRightMost => self.scroll_right_most(),
            Action::Outline => self.open_outline(),
            Action::SearchPage => self.start_search_prompt(SearchScope::Page),
            Action::SearchBook => self.start_search_prompt(SearchScope::Book),
            Action::ZoomIn => self.zoom_in(),
            Action::ZoomOut => self.zoom_out(),
            Action::FontIncrease => self.font_increase(),
            Action::FontDecrease => self.font_decrease(),
            Action::ResetView => self.reset_view(),
            Action::RotateRight => self.rotate(true),
            Action::RotateLeft => self.rotate(false),
            Action::ToggleSpread => self.toggle_spread(),
            Action::Copy => self.copy_selection(),
            Action::Back => self.go_back(),
            Action::Forward => self.go_forward(),
        }
    }

    fn install_page(&mut self, page: RenderedPage) {
        let page_changed = self.page != page.page
            || self.pages != page.pages
            || self.rotation != page.rotation
            || (self.font_scale - page.font_scale).abs() > 1.0e-4;
        // A page arriving must not clear the swipe state: a long flick can
        // still be emitting momentum after the turn, and clearing `spent`
        // here would let that same gesture flip a second page. The gesture
        // gap in `PagedSwipe` ends it instead.
        // A re-layout rescales the bitmap, so the glide's remaining distance,
        // stored in bitmap pixels, no longer describes the same motion. A
        // strip re-center keeps the scale locked and must not cancel it.
        if (self.rotation != page.rotation)
            || (self.font_scale - page.font_scale).abs() > 1.0e-4
            || (self.scale - page.scale).abs() > 1.0e-4
        {
            self.scroll_glide = None;
        }
        let new_scale = page.scale;
        let zoom_anchor = if page_changed {
            self.pending_zooms.clear();
            None
        } else {
            self.pending_zooms
                .front()
                .filter(|pending| (pending.expected_scale - new_scale).abs() < 1.0e-4)
                .map(|pending| (pending.anchor, pending.screen))
        };
        if zoom_anchor.is_some() {
            self.pending_zooms.pop_front();
        }

        // A stale scroll strip that no longer contains the anchor cannot
        // represent the current position. Dropping it instead of snapping to
        // its focus page keeps fast scrolling stable; ask for a fresh window
        // that actually includes the anchor.
        if self.scroll_mode()
            && page.layout == Layout::Scroll
            && self.bitmap.is_some()
            && self.scroll_keep_anchor
            && !page.pages.is_empty()
            && !page.pages.contains(&self.scroll_anchor)
        {
            self.scroll_recenter_pending = None;
            self.request_scroll_recenter(self.scroll_before());
            return;
        }

        // Scroll positions are stored in bitmap pixels, which scale with the
        // window. Capture the old geometry so a resize can preserve the
        // fraction of the page that is scrolled past, not just the raw pixel
        // offset.
        let old_scroll_layout = self.scroll_mode();
        let old_scroll_anchor = self.scroll_anchor;
        let old_scroll_in_page = self.scroll_in_page;
        let old_page_height = self
            .page_heights
            .get(self.scroll_anchor_index())
            .copied()
            .unwrap_or(0) as f32;
        // A scroll re-center changes the strip pages without being a jump, so
        // it must not disturb the horizontal pan or an active selection.
        let scroll_recenter = self.scroll_keep_anchor;

        self.page = page.page;
        self.pages = page.pages;
        self.page_widths = page.page_widths;
        self.right_to_left = page.right_to_left;
        self.spread_gap = page.gap;
        self.layout = page.layout;
        self.page_offsets = page.page_offsets;
        self.page_heights = page.page_heights;
        self.page_count = page.page_count;
        self.scale = new_scale;
        self.page_fit = page.fit;
        self.font_scale = page.font_scale;
        self.reflowable = page.reflowable;
        self.line_height = page.line_height;
        self.rotation = page.rotation;
        self.highlights = page.highlights;
        self.links = page.links;
        self.text = page.text;
        // The worker interpolates one canvas color from samples spread across
        // the whole book. Keep it for the session so embedded images and PDF
        // pages cannot flip the shell color while reading.
        if self.book_background.is_none() {
            self.book_background = Some(page.book_background);
        }
        let page_background = self.document_background();
        // A color-free CSS lets the document decide the theme. Apply that one
        // palette when the first page reveals the book's canvas.
        let theme_changed = self.follow_document_theme && self.theme.window != page_background;
        self.bitmap = Some(page.bitmap);
        self.page_revision = self.page_revision.wrapping_add(1);
        self.resize_preview = false;
        self.window_index = window_index_for(&self.pages, self.page);
        self.spread_offset = if self.scroll_mode() {
            0.0
        } else {
            self.normal_offset()
        };
        if page_changed && !scroll_recenter {
            self.clear_selection();
            self.scroll_x = 0.0;
            self.scroll_y = 0.0;
        } else if let Some((anchor, screen)) = zoom_anchor {
            self.place_page_point(anchor, screen);
        }
        if self.scroll_mode() {
            // A re-center, zoom, or resize keeps the visual anchor. A real page
            // jump resets to the top of the target page, matching paged mode.
            let keep = (self.scroll_keep_anchor || !page_changed)
                && self.pages.contains(&self.scroll_anchor);
            if !keep {
                self.scroll_anchor = self.page;
                self.scroll_in_page = 0.0;
            }
            let index = self.scroll_anchor_index();
            // A re-render at a new scale changes the bitmap pixel geometry.
            // Keep the same fraction of the page under the viewport top so a
            // resize or re-center does not visibly drift.
            if zoom_anchor.is_none()
                && keep
                && old_scroll_layout
                && old_scroll_anchor == self.scroll_anchor
                && old_page_height > 0.0
            {
                let new_page_height = self.page_heights.get(index).copied().unwrap_or(0) as f32;
                if new_page_height > 0.0 {
                    self.scroll_in_page = old_scroll_in_page * (new_page_height / old_page_height);
                }
            }
            let start = self.page_offsets.get(index).copied().unwrap_or(0) as f32;
            let next = self
                .page_offsets
                .get(index + 1)
                .copied()
                .unwrap_or_else(|| page_offsets_end(&self.page_offsets, &self.page_heights, index))
                as f32;
            self.scroll_in_page = self.scroll_in_page.clamp(0.0, (next - start).max(0.0));
            self.scroll_keep_anchor = false;
            self.scroll_recenter_pending = None;
            // Replay any scroll that arrived while this strip was rendering.
            // If it still runs past the new strip, it stays pending and the
            // prefetch below requests yet another window.
            let pending = std::mem::take(&mut self.scroll_pending);
            if pending.abs() > 0.01 {
                self.scroll_document(pending * self.display_scale());
            } else {
                self.maybe_prefetch_scroll();
            }
        } else {
            self.scroll_anchor = self.page;
            self.scroll_in_page = 0.0;
            self.scroll_keep_anchor = false;
            self.scroll_recenter_pending = None;
            self.scroll_pending = 0.0;
        }
        if self.pending_zooms.is_empty() {
            self.last_requested_scale = new_scale;
        }
        self.status = if self.highlights.is_empty() {
            None
        } else {
            Some(format!("{} match(es)", self.highlights.len()))
        };
        self.clamp_scroll();
        if theme_changed {
            self.theme = Theme::from_document(page_background);
            self.invalidate_theme();
        }
        // The first page fixes the book's canvas. Refresh the baked outline
        // tint once so the rail and veil agree with that canvas.
        if self.outline_open {
            self.ensure_outline_window();
        }
        // Outline entries are previews until Enter keeps them, so only a
        // settled page belongs in the progress file.
        self.record_reading(self.reading_page());
        self.update_title();
        self.request_redraw();
    }

    fn handle_page(&mut self, page: RenderedPage) {
        let window = self.viewport();
        if page.viewport != window && page.fit == Fit::Page {
            // The window settled on a different size after this strip was laid
            // out (the first map often lands a few pixels off the requested
            // size). Installing it would resize the text for one frame, so
            // wait for a render that matches the window instead. An explicit
            // zoom keeps the bitmap independent of the viewport, so it is
            // installed as usual.
            if self.last_viewport_sent != Some(window) {
                self.send_viewport();
            }
            self.request_redraw();
            return;
        }
        self.pending_turn = None;
        self.install_page(page);
        if self.pending_layout_status {
            self.pending_layout_status = false;
            self.status = Some(
                match self.layout {
                    Layout::Scroll => "continuous scroll",
                    Layout::Spread => "two-page spread",
                }
                .to_string(),
            );
        }
        if let Some(resume) = self.resume_page.take() {
            if self.page == resume {
                self.status = Some(format!("resumed at page {resume}"));
                self.update_title();
                self.request_redraw();
            }
        }
    }

    fn can_slide(&self, direction: TurnDirection) -> bool {
        if self.layout != Layout::Spread {
            return false;
        }
        let step = self.spread_turn.pages();
        match direction {
            TurnDirection::Next => {
                // The destination spread needs both of its pages in the strip.
                self.window_index + step + 1 < self.page_widths.len()
                    && self
                        .page_count
                        .is_none_or(|count| self.page + step <= count)
            }
            TurnDirection::Prev => self.window_index >= step && self.page > step,
        }
    }

    fn start_slide(&mut self, direction: TurnDirection) {
        let step = self.spread_turn.pages();
        let target_index = match direction {
            TurnDirection::Next => self.window_index + step,
            TurnDirection::Prev => self.window_index - step,
        };
        let from = self.spread_offset;
        let target_slot = self.visible_left_slot_for(target_index);
        let target_visible = self.page_widths.len().saturating_sub(target_index).min(2);
        let to = self.offset_for_index(target_slot);
        let to_width = self.width_for_index(target_slot, target_visible);
        self.animation = Some(SpreadAnimation {
            timeline: Timeline::new(self.page_turn_duration),
            from,
            to,
            to_width,
            page_revision: self.page_revision,
            progress: 0.0,
            command: direction,
        });
        self.request_redraw();
    }

    /// Whether the in-flight turn can cross-fade instead of sliding.
    ///
    /// The fade draws the old and new spread windows from the same strip
    /// texture, so both must have the same width and the bitmap must upload as
    /// a single tile. Anything else keeps the existing slide.
    fn crossfade_ready(&self) -> bool {
        let Some(animation) = self.animation.as_ref() else {
            return false;
        };
        if self.scroll_mode() {
            return false;
        }
        // A resize preview draws the old strip at a fitted scale; let the
        // slide keep moving until the worker lands the new bitmap.
        if self.resize_preview {
            return false;
        }
        let Some(page) = self.bitmap.as_ref() else {
            return false;
        };
        if animation.page_revision != self.page_revision {
            return false;
        }
        let width = self.visible_width();
        if width == 0 || animation.to_width != width {
            return false;
        }
        let Some(gpu) = self.gpu.as_ref() else {
            return false;
        };
        if !gpu.can_crossfade(page.width, page.height) {
            return false;
        }
        let from = animation.from.round() as i32;
        let to = animation.to.round() as i32;
        let width = width as i32;
        from >= 0 && to >= 0 && from + width <= page.width as i32 && to + width <= page.width as i32
    }

    /// Cross-fade parameters for the current frame: old offset, new offset,
    /// new spread width, and eased progress.
    fn crossfade(&self) -> Option<(i32, i32, u32, f32)> {
        if !self.crossfade_ready() {
            return None;
        }
        let animation = self.animation.as_ref()?;
        Some((
            animation.from.round() as i32,
            animation.to.round() as i32,
            animation.to_width,
            animation.progress,
        ))
    }

    fn tick_animation(&mut self) {
        let Some(revision) = self
            .animation
            .as_ref()
            .map(|animation| animation.page_revision)
        else {
            return;
        };
        if revision != self.page_revision {
            // A resize installed a differently scaled strip while the turn
            // was running. Its pixel offsets no longer describe this bitmap,
            // so land the turn now instead of interpolating stale values.
            if let Some(animation) = self.animation.take() {
                self.land_turn(animation.command);
            }
            return;
        }
        // Sample the shared timeline first: `None` means the turn is over, so
        // land it on the exact destination instead of extrapolating.
        let now = Instant::now();
        let Some(eased) = self
            .animation
            .as_ref()
            .and_then(|animation| animation.timeline.progress(now))
        else {
            self.finish_animation();
            return;
        };
        // Read this before taking the mutable borrow below.
        let crossfade = self.crossfade_ready();
        let Some(animation) = self.animation.as_mut() else {
            return;
        };
        animation.progress = eased;
        if crossfade {
            // Keep the old spread under the pointer and hit-testing until the
            // fade lands; the shader mixes the new window on top.
            self.spread_offset = animation.from;
        } else {
            self.spread_offset = animation.from + (animation.to - animation.from) * eased;
        }
        self.request_redraw();
    }

    fn finish_animation(&mut self) {
        let Some(animation) = self.animation.take() else {
            return;
        };
        self.spread_offset = animation.to;
        self.land_turn(animation.command);
    }

    /// Send the page command for a finished turn without moving the current
    /// bitmap; used when a resize has already rebased the strip.
    fn land_turn(&mut self, command: TurnDirection) {
        self.pending_turn = Some(command);
        self.send(match command {
            TurnDirection::Next => Command::NextPage,
            TurnDirection::Prev => Command::PrevPage,
        });
        self.request_redraw();
    }

    fn handle_worker_event(&mut self, event_loop: &ActiveEventLoop, event: WorkerEvent) {
        match event {
            WorkerEvent::Page(page) => {
                self.handle_page(*page);
            }
            WorkerEvent::Outline(entries) => {
                self.outline = entries;
                if self.outline.is_empty() {
                    if self.outline_open {
                        self.outline_open = false;
                        self.outline_spring = None;
                        self.outline_preview = None;
                        self.outline_preview_origin = None;
                        self.outline_origin_entry = None;
                        self.send_viewport();
                    }
                } else if self.outline_open {
                    self.outline_preview = None;
                    let origin_page = self
                        .outline_preview_origin
                        .unwrap_or_else(|| self.reading_page());
                    self.outline_origin_entry = outline_entry_for_page(&self.outline, origin_page);
                    self.outline_selected = outline_selection_for_page(&self.outline, origin_page);
                    // The rows changed meaning with the new outline, so land
                    // on the selection instead of gliding through old ones.
                    self.snap_outline_selection();
                }
                self.update_title();
                self.request_redraw();
            }
            WorkerEvent::OutlineBitmap { start, bitmap } => {
                let expected = OutlineRequest {
                    width: self.outline_width(),
                    start,
                    background: self.document_background(),
                };
                if self.outline_requested != Some(expected) {
                    return;
                }
                self.outline_bitmap_width = expected.width;
                self.outline_bitmap_background = expected.background;
                self.outline_bitmap = Some(bitmap);
                self.outline_revision = self.outline_revision.wrapping_add(1);
                self.outline_bitmap_start = start;
                self.outline_requested = None;
                // Only fetch the part of the outline that is visible. Do not
                // move the scroll position here: mouse-wheel scrolling must
                // not snap back to a selection that has scrolled off-screen.
                self.ensure_outline_window();
                self.request_redraw();
            }
            WorkerEvent::Status(status) => {
                self.outline_requested = None;
                self.status = Some(status);
                self.update_title();
            }
            WorkerEvent::Error(e) => {
                eprintln!("{TITLE}: {e}");
                // A failed render would otherwise leave a page-turn or
                // outline request waiting forever.
                self.pending_turn = None;
                self.outline_requested = None;
                self.status = Some(e);
                self.update_title();
            }
            WorkerEvent::Fatal(e) => {
                eprintln!("{TITLE}: {e}");
                event_loop.exit();
            }
        }
    }

    fn page_vertical_offset(&self, page_height: u32) -> i32 {
        let (_, viewport_h) = self.viewport();
        let height = (page_height as f32 * self.display_scale()).round() as i32;
        ((viewport_h as i32 - height) / 2).max(0)
    }

    fn page_origin(&self) -> Option<(i32, i32)> {
        let bitmap = self.bitmap.as_ref()?;
        let scale = self.display_scale();
        if self.scroll_mode() {
            return Some((
                self.page_left_offset(bitmap.width) - (self.scroll_x * scale).round() as i32,
                -((self.scroll_position() * scale).round() as i32),
            ));
        }
        let visible = self.visible_width();
        Some((
            self.page_left_offset(visible)
                - (self.spread_offset * scale).round() as i32
                - (self.scroll_x * scale).round() as i32,
            self.page_vertical_offset(bitmap.height) - (self.scroll_y * scale).round() as i32,
        ))
    }

    fn page_left_offset(&self, page_width: u32) -> i32 {
        let width = (page_width as f32 * self.display_scale()).round().max(1.0) as u32;
        page_left_offset(self.viewport(), self.content_left(), width)
    }

    fn page_coords(&self, position: PhysicalPosition<f64>) -> Option<(f32, f32)> {
        if position.x < self.content_left() as f64 {
            return None;
        }
        let page = self.bitmap.as_ref()?;
        let scale = self.display_scale();
        let (x0, y0) = self.page_origin()?;
        let x = (position.x as f32 - x0 as f32) / scale;
        let y = (position.y as f32 - y0 as f32) / scale;
        if self.scroll_mode() {
            if x < 0.0 || x >= page.width as f32 || y < 0.0 || y >= page.height as f32 {
                return None;
            }
            return Some((x, y));
        }
        let left = self.spread_offset;
        let right = left + self.visible_width() as f32;
        if x < left || x >= right || y < 0.0 || y >= page.height as f32 {
            return None;
        }
        Some((x, y))
    }

    fn link_at(&self, position: PhysicalPosition<f64>) -> Option<&RenderedLink> {
        let (x, y) = self.page_coords(position)?;
        self.links.iter().find(|link| {
            x >= link.bounds.x0 as f32
                && x < link.bounds.x1 as f32
                && y >= link.bounds.y0 as f32
                && y < link.bounds.y1 as f32
        })
    }

    fn clear_selection(&mut self) {
        self.selection = None;
        self.selecting = false;
        self.selection_dragged = false;
    }

    fn handle_cursor_moved(&mut self, position: PhysicalPosition<f64>) {
        let previous = self.cursor;
        self.cursor = Some(position);
        if self.command_menu.is_some() || self.resize_preview {
            return;
        }
        if self.panning {
            if let Some(previous) = previous {
                // Paged mode has no pixel scrolling; only the continuous
                // model follows a drag.
                if self.scroll_mode() {
                    self.scroll_horizontal(-(position.x - previous.x) as f32);
                    self.scroll_vertical(-(position.y - previous.y) as f32);
                }
            }
            return;
        }
        if !self.selecting {
            return;
        }
        let Some((x, y)) = self.page_coords(position) else {
            return;
        };
        let Some(index) = self.text.position_at(x, y) else {
            return;
        };
        if let Some(selection) = self.selection.as_mut() {
            if selection.focus != index {
                selection.focus = index;
                self.selection_dragged = true;
                self.request_redraw();
            }
        }
    }

    fn handle_mouse_input(&mut self, state: ElementState) {
        if self.command_menu.is_some() || self.resize_preview {
            return;
        }
        match state {
            ElementState::Pressed => {
                self.finish_animation();
                // Retry a startup activation that the host could not complete
                // before the window was ready. Once successful this is a no-op.
                if let Some(window) = self.window.as_ref() {
                    self.activation.activate(window);
                }
                self.clear_selection();
                let Some(position) = self.cursor else {
                    return;
                };
                if let Some(link) = self.link_at(position).cloned() {
                    self.follow_link(link.target);
                    return;
                }
                let Some((x, y)) = self.page_coords(position) else {
                    return;
                };
                let Some(index) = self.text.position_at(x, y) else {
                    return;
                };
                self.selection = Some(TextSelection {
                    anchor: index,
                    focus: index,
                });
                self.selecting = true;
                self.request_redraw();
            }
            ElementState::Released => {
                if self.selecting {
                    self.selecting = false;
                    if !self.selection_dragged {
                        self.selection = None;
                    }
                    self.request_redraw();
                }
            }
        }
    }

    fn copy_selection(&mut self) {
        let Some(selection) = self.selection else {
            self.status = Some("no text selected".to_string());
            self.update_title();
            return;
        };
        let (start, end) = selection.bounds();
        let text = self.text.text_for_range(start, end);
        if text.is_empty() {
            self.status = Some("no text selected".to_string());
            self.update_title();
            return;
        }

        if self.clipboard.is_none() {
            match ClipboardHandle::spawn(self.proxy.clone()) {
                Ok(clipboard) => self.clipboard = Some(clipboard),
                Err(e) => {
                    self.status = Some(e);
                    self.update_title();
                    return;
                }
            }
        }
        if self
            .clipboard
            .as_ref()
            .is_some_and(|clipboard| clipboard.copy(text))
        {
            self.status = Some("copying…".to_string());
        } else {
            self.status = Some("clipboard unavailable".to_string());
        }
        self.update_title();
    }

    fn handle_mouse_wheel(&mut self, delta: MouseScrollDelta) {
        if self.resize_preview {
            return;
        }
        let line_step = self.scroll_line_step();
        let (dx, dy, smooth) = match delta {
            MouseScrollDelta::LineDelta(x, y) => (x * line_step, y * line_step, true),
            MouseScrollDelta::PixelDelta(pos) => (pos.x as f32, pos.y as f32, false),
        };
        if self.command_menu.is_some() {
            // The command panel is a row grid, so wheel motion steps whole
            // rows and wraps with the keyboard. While a key sequence is
            // pending it scrolls the candidate grid; otherwise it moves the
            // selection, which keeps the focused row visible. Accumulating
            // the fractional part keeps high-resolution touchpad deltas
            // usable.
            self.menu_wheel += dy / line_step;
            let steps = self.menu_wheel.trunc() as isize;
            self.menu_wheel -= steps as f32;
            if steps != 0 {
                if self.menu_keys.has_pending() {
                    self.scroll_menu_candidates(-steps);
                } else {
                    self.move_menu_selection(-steps);
                }
            }
            return;
        }
        if self.outline_open {
            self.finish_animation();
            self.outline_spring = None;
            let (min, max) = self.outline_scroll_bounds();
            let current = self.outline_scroll;
            let proposed = current - dy;
            // Wrap at the flush edges. Only a step that pushes past an edge
            // in the direction it is already travelling wraps, so a list
            // parked in the elastic margin can still slide back to normal.
            self.outline_scroll = if proposed < min && proposed < current {
                max
            } else if proposed > max && proposed > current {
                min
            } else {
                proposed
            };
            self.ensure_outline_window();
            self.request_redraw();
            return;
        }
        if self.modifiers.control_key() {
            self.finish_animation();
            if dy > 0.0 {
                self.zoom_in();
            } else if dy < 0.0 {
                self.zoom_out();
            }
        } else if self.modifiers.shift_key() {
            if self.scroll_mode() {
                self.finish_animation();
                let amount = if dx.abs() > 0.0 { dx } else { dy };
                self.scroll_horizontal(amount);
            } else {
                // Shift turns a vertical wheel into a sideways gesture. Paged
                // mode reads only that horizontal component.
                let horizontal = if dx.abs() > 0.0 { dx } else { dy };
                self.turn_page_from_swipe(horizontal, 0.0, smooth);
            }
        } else if self.scroll_mode() {
            self.finish_animation();
            if smooth && self.scroll_mode() {
                // Discrete wheel notches glide like the key steps.
                self.scroll_smoothly(-dy);
            } else {
                // Direct pixel input takes over from an in-flight glide
                // instead of adding to it, matching how a browser interrupts
                // smooth scrolling.
                if !smooth {
                    self.scroll_glide = None;
                }
                self.scroll_vertical(-dy);
            }
        } else {
            // A paged spread has nothing to scroll. Vertical wheel and
            // trackpad motion is ignored; a horizontal swipe flips a page.
            self.turn_page_from_swipe(dx, dy, smooth);
        }
    }

    /// Apply a paged-mode wheel or trackpad delta. Vertical motion does
    /// nothing; a sideways gesture turns exactly one page.
    fn turn_page_from_swipe(&mut self, dx: f32, dy: f32, smooth: bool) {
        match self.paged_swipe.push(dx, dy, smooth, Instant::now()) {
            Some(PagedSwipeStep::Next) => self.next_page(),
            Some(PagedSwipeStep::Prev) => self.prev_page(),
            None => {}
        }
    }

    /// Paint search highlights and the text selection on top of a rendered
    /// page or scroll strip. `origin_x`/`y0` are the bitmap's top-left on
    /// screen and `scale` converts bitmap pixels to device pixels.
    fn draw_text_overlays(
        &self,
        list: &mut DrawList,
        origin_x: i32,
        y0: i32,
        scale: f32,
        clip: Rect,
    ) {
        let scaled = |value: u32| (value as f32 * scale).round() as i32;
        for highlight in &self.highlights {
            list.solid(
                Rect::new(
                    origin_x + scaled(highlight.x0),
                    y0 + scaled(highlight.y0),
                    (scaled(highlight.x1) - scaled(highlight.x0)).max(1),
                    (scaled(highlight.y1) - scaled(highlight.y0)).max(1),
                ),
                rgb(self.theme.search_highlight, self.theme.search_alpha),
                clip,
            );
        }

        if let Some(selection) = self.selection {
            let (start, end) = selection.bounds();
            if start < self.text.chars.len() {
                let end = end.min(self.text.chars.len() - 1);
                for ch in &self.text.chars[start..=end] {
                    list.solid(
                        Rect::new(
                            origin_x + scaled(ch.rect.x0),
                            y0 + scaled(ch.rect.y0),
                            (scaled(ch.rect.x1) - scaled(ch.rect.x0)).max(1),
                            (scaled(ch.rect.y1) - scaled(ch.rect.y0)).max(1),
                        ),
                        rgb(self.theme.selection_highlight, self.theme.selection_alpha),
                        clip,
                    );
                }
            }
        }
    }

    fn draw(&mut self) {
        self.tick_scroll_glide();
        self.tick_animation();
        self.tick_outline_spring();
        let Some(window) = self.window.clone() else {
            return;
        };
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        if self.command_menu.is_some() {
            self.ensure_command_menu_bitmap((size.width, size.height));
        }
        self.ensure_prompt_bitmap((size.width, size.height));
        self.ensure_loading_bitmap((size.width, size.height));

        let viewport = (size.width, size.height);
        let content_left = self.content_left();
        let vw = size.width as i32;
        let vh = size.height as i32;
        let full = Rect::new(0, 0, vw, vh);
        let mut list = DrawList::new();

        if self.resize_preview && !self.scroll_mode() {
            if let Some(page) = self.bitmap.as_ref() {
                let visible = self.visible_width().max(1) as f32;
                let content_w = (vw - content_left).max(1) as f32;
                let scale = (content_w / visible).min(vh as f32 / page.height.max(1) as f32);
                let target_w = (page.width as f32 * scale).round().max(1.0) as i32;
                let target_h = (page.height as f32 * scale).round().max(1.0) as i32;
                let visible_w = (visible * scale).round().max(1.0) as i32;
                let window_left = page_left_offset(viewport, content_left, visible_w as u32);
                let origin_x = window_left - (self.spread_offset * scale).round() as i32;
                let y0 = ((vh - target_h) / 2).max(0);
                let clip = Rect::new(window_left, 0, visible_w.min(vw), vh);
                list.texture(
                    PAGE_TEXTURE,
                    Rect::new(origin_x, y0, target_w, target_h),
                    clip,
                );
            }
        } else if let Some(page) = self.bitmap.as_ref() {
            if self.scroll_mode() {
                // The strip is already laid out top-to-bottom at the reading
                // scale. A resize preview only needs a width fit; normal
                // frames draw at the worker's scale and scroll through the
                // strip via the saved anchor.
                let content_w = (vw - content_left).max(1);
                let scale = if self.resize_preview {
                    // A preview also keeps the scroll column's side margins
                    // instead of stretching the old bitmap edge to edge.
                    let content = content_w.max(1) as u32;
                    let target = content
                        .saturating_sub(scroll_side_margin(content).saturating_mul(2))
                        .max(1) as f32;
                    (target / page.width.max(1) as f32).max(0.01)
                } else {
                    self.display_scale()
                };
                let bw = (page.width as f32 * scale).round().max(1.0) as i32;
                let bh = (page.height as f32 * scale).round().max(1.0) as i32;
                let origin_x =
                    content_left + ((content_w - bw) / 2) - (self.scroll_x * scale).round() as i32;
                let y0 = -(self.scroll_position() * scale).round() as i32;
                let clip = Rect::new(content_left, 0, content_w, vh);
                list.texture(PAGE_TEXTURE, Rect::new(origin_x, y0, bw, bh), clip);
                self.draw_text_overlays(&mut list, origin_x, y0, scale, clip);
            } else {
                let scale = self.display_scale();
                let bw = (page.width as f32 * scale).round().max(1.0) as i32;
                let bh = (page.height as f32 * scale).round().max(1.0) as i32;
                let visible_width = self.visible_width() as i32;
                let display_width = (visible_width as f32 * scale).round().max(1.0) as i32;
                let window_left = page_left_offset(viewport, content_left, display_width as u32)
                    - (self.scroll_x * scale).round() as i32;
                let y0 =
                    self.page_vertical_offset(page.height) - (self.scroll_y * scale).round() as i32;
                let clip = Rect::new(window_left, 0, display_width, vh);
                if let Some((from, to, to_width, progress)) = self.crossfade() {
                    // Both windows are the same size, so they share one
                    // destination rect. The old spread stays opaque and the
                    // new one is blended on top: exactly `mix(old, new, t)`.
                    let dst = Rect::new(window_left, y0, display_width, bh);
                    let envelope = 4.0 * progress * (1.0 - progress);
                    let blur = CROSSFADE_BLUR_PX / scale.max(0.01) * envelope;
                    let src_h = page.height as i32;
                    list.texture_region(
                        PAGE_TEXTURE,
                        dst,
                        Some(Rect::new(from, 0, visible_width, src_h)),
                        clip,
                        [1.0, 1.0, 1.0, 1.0],
                        blur,
                    );
                    // The highlights and selection belong to the old page.
                    // Draw them between the layers so the incoming page fades
                    // over them, instead of dropping them for the whole turn.
                    let old_origin = window_left - (from as f32 * scale).round() as i32;
                    self.draw_text_overlays(&mut list, old_origin, y0, scale, clip);
                    list.texture_region(
                        PAGE_TEXTURE,
                        dst,
                        Some(Rect::new(to, 0, to_width as i32, src_h)),
                        clip,
                        [1.0, 1.0, 1.0, progress],
                        blur,
                    );
                } else {
                    let origin_x = window_left - (self.spread_offset * scale).round() as i32;
                    list.texture(PAGE_TEXTURE, Rect::new(origin_x, y0, bw, bh), clip);
                    self.draw_text_overlays(&mut list, origin_x, y0, scale, clip);
                }
            }
        }

        if let Some(loading) = self.loading_bitmap.as_ref() {
            let panel_x = ((vw - loading.width as i32) / 2).max(0);
            let panel_y = ((vh - loading.height as i32) / 2).max(0);
            list.texture(
                LOADING_TEXTURE,
                Rect::new(
                    panel_x,
                    panel_y,
                    loading.width as i32,
                    loading.height as i32,
                ),
                full,
            );
        }

        if self.outline_open && !self.outline.is_empty() {
            let panel_w = (self.outline_width() as i32).min(vw);
            let panel_clip = Rect::new(0, 0, panel_w, vh);
            list.solid(panel_clip, rgb(self.theme.outline.panel, 1.0), full);

            if let Some(panel) = self.outline_bitmap.as_ref() {
                let row_height = OUTLINE_ROW_HEIGHT as i32;
                // The spring position is fractional. Round once and use the
                // same integer for the bitmap and the selection overlay so the
                // band never drifts by a pixel from its row.
                let scroll = self.outline_scroll.round() as i32;
                let top = self.outline_bitmap_start as i32 * row_height - scroll;
                list.texture(
                    OUTLINE_TEXTURE,
                    Rect::new(0, top, panel.width as i32, panel.height as i32),
                    panel_clip,
                );
                // Selection is a GPU overlay, not part of the bitmap. Moving
                // it costs two quads and never re-renders or re-uploads the
                // outline texture while a key is held.
                if panel_w > 0 {
                    let selected_top = self.outline_selected as i32 * row_height - scroll;
                    list.solid(
                        Rect::new(0, selected_top, panel_w, row_height),
                        rgb(self.theme.outline.selected_text, OUTLINE_SELECTION_BRIGHTEN),
                        panel_clip,
                    );
                    list.solid(
                        Rect::new(0, selected_top, OUTLINE_RAIL_WIDTH, row_height),
                        rgb(self.theme.accent, 1.0),
                        panel_clip,
                    );
                }
            }

            if panel_w > 0 {
                list.solid(
                    Rect::new(panel_w - 1, 0, 1, vh),
                    rgb(self.theme.outline_border, 1.0),
                    full,
                );
            }
        }

        if let (Some(menu), Some((panel_x, panel_y))) = (
            self.command_menu.as_ref(),
            self.command_menu_position(viewport),
        ) {
            if let Some(panel) = menu.bitmap.as_ref() {
                list.texture(
                    MENU_TEXTURE,
                    Rect::new(panel_x, panel_y, panel.width as i32, panel.height as i32),
                    full,
                );
            }
        }

        if let Some(prompt) = self.prompt_bitmap.as_ref() {
            let panel_x = ((vw - prompt.width as i32) / 2).max(0);
            let panel_y = (vh - prompt.height as i32 - 40).max(0);
            list.texture(
                PROMPT_TEXTURE,
                Rect::new(panel_x, panel_y, prompt.width as i32, prompt.height as i32),
                full,
            );
        }

        let Some(gpu) = self.gpu.as_mut() else {
            return;
        };
        gpu.resize(size.width, size.height);
        if let Some(page) = self.bitmap.as_ref() {
            gpu.upload(PAGE_TEXTURE, self.page_revision, page);
        }
        if let Some(panel) = self.outline_bitmap.as_ref() {
            gpu.upload(OUTLINE_TEXTURE, self.outline_revision, panel);
        }
        if let Some(menu) = self.command_menu.as_ref() {
            if let Some(panel) = menu.bitmap.as_ref() {
                gpu.upload(MENU_TEXTURE, menu.revision, panel);
            }
        }
        if let Some(prompt) = self.prompt_bitmap.as_ref() {
            gpu.upload(PROMPT_TEXTURE, prompt.revision, &prompt.bitmap);
        }
        if let Some(loading) = self.loading_bitmap.as_ref() {
            gpu.upload(LOADING_TEXTURE, loading.revision, &loading.bitmap);
        }

        window.pre_present_notify();
        match gpu.render(rgb(self.theme.window, 1.0), &list) {
            Ok(true) => self.show_window(),
            Ok(false) => {
                // A hidden window can miss a frame on some compositors. Ask
                // for another frame instead of leaving it invisible.
                if !self.window_shown {
                    window.request_redraw();
                }
            }
            Err(e) => {
                eprintln!("{TITLE}: present failed: {e}");
                self.show_window();
            }
        }
    }

    fn show_window(&mut self) {
        if self.window_shown {
            return;
        }
        if let Some(window) = self.window.as_ref() {
            window.set_visible(true);
        }
        self.window_shown = true;
        self.request_redraw();
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let title = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| TITLE.to_string());
        let attributes = Window::default_attributes()
            .with_title(title)
            .with_inner_size(LogicalSize::new(1100.0, 900.0))
            .with_min_inner_size(LogicalSize::new(320.0, 240.0))
            // Keep the surface unmapped while wgpu initializes, then show it
            // only after a real frame is available.
            .with_visible(false);
        #[cfg(target_os = "linux")]
        let attributes = attributes.with_name("mureader", "mureader");

        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(e) => {
                eprintln!("{TITLE}: create window failed: {e}");
                event_loop.exit();
                return;
            }
        };
        let (viewport_w, viewport_h) = {
            let size = window.inner_size();
            (size.width.max(1), size.height.max(1))
        };
        // The worker can start before the GPU finishes initializing. Opening
        // the document waits for the full font catalog, which is scanning on
        // a background thread, so the window and loading card can appear
        // immediately.
        let worker = match WorkerHandle::spawn(self.proxy.clone()) {
            Ok(worker) => worker,
            Err(e) => {
                eprintln!("{TITLE}: {e}");
                event_loop.exit();
                return;
            }
        };
        let content_w = viewport_w;
        worker.send(Command::Viewport(content_w, viewport_h));
        self.last_viewport_sent = Some((content_w, viewport_h));
        self.worker = Some(worker);

        let gpu = match GpuRenderer::new(window.clone(), viewport_w, viewport_h) {
            Ok(gpu) => gpu,
            Err(e) => {
                eprintln!("{TITLE}: {e}");
                event_loop.exit();
                return;
            }
        };

        self.window = Some(window);
        self.gpu = Some(gpu);
        self.update_title();
        // Present the loading panel before mapping the window. If the
        // compositor refuses that first hidden frame, show the window anyway
        // and let the queued redraw fill it in.
        self.draw();
        self.show_window();
        if let Some(window) = self.window.as_ref() {
            window.set_ime_allowed(true);
            self.activation.activate(window);
        }
        self.request_redraw();
        if self.fonts_ready {
            self.open_document();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Worker(event) => self.handle_worker_event(event_loop, event),
            UserEvent::Fonts(fonts) => self.handle_fonts(fonts),
            UserEvent::Clipboard(notice) => match notice {
                ClipboardNotice::Copied(chars) => {
                    self.status = Some(format!("copied {chars} character(s)"));
                    self.update_title();
                }
                ClipboardNotice::Error(e) => {
                    eprintln!("{TITLE}: {e}");
                    self.clipboard = None;
                    self.status = Some(e);
                    self.update_title();
                }
            },
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.animation.is_some() || self.scroll_glide.is_some() || self.outline_spring.is_some()
        {
            self.request_redraw();
        }
        let now = Instant::now();
        let mut deadline = None;

        match self.pending_viewport {
            Some(at) if now >= at => {
                self.send_viewport();
                self.clamp_scroll();
                self.request_redraw();
            }
            Some(at) => deadline = Some(at),
            None => {}
        }

        let preview_due = self
            .outline_preview
            .as_ref()
            .is_some_and(|preview| now >= preview.at);
        if preview_due {
            if self.outline_spring.is_some() {
                // The selection is still moving. Keep the preview lazy and
                // check again after another frame's worth of settling.
                if let Some(preview) = self.outline_preview.as_mut() {
                    preview.at = now + OUTLINE_PREVIEW_POLL;
                }
            } else {
                let preview = self.outline_preview.take().expect("outline preview is due");
                if self.outline_open
                    && self.outline_preview_origin.is_some()
                    && preview.page != self.reading_page()
                {
                    self.clear_scroll_recenter();
                    self.send(Command::GotoPage(preview.page));
                }
            }
        }
        if let Some(preview) = self.outline_preview.as_ref() {
            deadline = Some(deadline.map_or(preview.at, |current| current.min(preview.at)));
        }

        if let Some(deadline) = deadline {
            event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
        } else {
            // `WaitUntil` persists after its deadline: leaving it set makes
            // the event loop wake immediately on every iteration and burn
            // CPU. Go back to sleeping once the debounce has run.
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                // The first configure after mapping reports the size the worker
                // was already told about. Treating it as a resize would switch
                // on the preview path for one debounce interval and visibly
                // rescale the text even though nothing moved.
                if self.pending_viewport.is_none()
                    && self.last_viewport_sent == Some((size.width, size.height))
                {
                    return;
                }
                self.finish_animation();
                self.scroll_glide = None;
                if let Some(menu) = self.command_menu.as_mut() {
                    menu.dirty = true;
                }
                if size.width == 0 || size.height == 0 {
                    return;
                }
                self.pending_zooms.clear();
                self.last_requested_scale = self.scale;
                // Before the first page exists there is nothing to preview and
                // the first render should use the size the compositor settled
                // on, so skip the debounce.
                if self.bitmap.is_none() {
                    self.send_viewport();
                } else {
                    self.schedule_viewport();
                }
                self.clamp_scroll();
                // The outline width follows the window, so re-center its
                // selection and re-lay out its rows while the resize is
                // already being debounced.
                if self.outline_open {
                    self.snap_outline_selection();
                }
                self.request_redraw();
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::Ime(Ime::Commit(text)) => self.commit_text(&text),
            WindowEvent::RedrawRequested => self.draw(),
            WindowEvent::KeyboardInput { event, .. } => self.handle_key(event_loop, event),
            WindowEvent::CursorMoved { position, .. } => self.handle_cursor_moved(position),
            WindowEvent::CursorLeft { .. } => {
                // A button release may not be delivered after the pointer
                // leaves the surface; stop extending the selection.
                self.selecting = false;
                self.panning = false;
            }
            WindowEvent::Focused(false) => {
                self.selecting = false;
                self.panning = false;
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => self.handle_mouse_input(state),
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Middle,
                ..
            } => {
                if self.command_menu.is_none() {
                    self.panning = state == ElementState::Pressed;
                }
            }
            WindowEvent::MouseWheel { delta, .. } => self.handle_mouse_wheel(delta),
            _ => {}
        }
    }
}

fn open_external(uri: &str) -> Result<(), String> {
    let scheme = uri
        .split_once(':')
        .map(|(scheme, _)| scheme.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(scheme.as_str(), "http" | "https" | "mailto") {
        return Err(format!("unsupported external link: {uri}"));
    }

    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "start", ""]);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let mut command = std::process::Command::new("xdg-open");

    let mut child = command
        .arg(uri)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| format!("cannot open {uri}: {error}"))?;
    // Reap the handler without blocking the UI thread.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn scroll_menu_to_selection(menu: &mut CommandMenu, count: usize) {
    let count = count.max(1);
    let rows = menu.rows.clamp(1, count);
    let selected = menu.selected.min(count.saturating_sub(1));
    if selected < menu.scroll {
        menu.scroll = selected;
    } else if selected >= menu.scroll + rows {
        menu.scroll = selected + 1 - rows;
    }
    menu.scroll = menu.scroll.min(count.saturating_sub(rows));
    menu.rows = rows;
    menu.selected = selected;
}

/// Scroll offset that centers the selected outline row.
///
/// A list shorter than the viewport is centered as a whole. A taller list
/// keeps its normal resting position flush with the panel: the selected row is
/// centered when it is in the middle, but the first and last rows pull the
/// list past the edge by the small elastic margin instead of half a viewport.
fn outline_centered_scroll(
    len: usize,
    selected: usize,
    viewport_h: u32,
    row_height: u32,
    edge_blank: f32,
) -> f32 {
    let viewport_h = viewport_h as f32;
    let row_height = row_height.max(1) as f32;
    let height = len as f32 * row_height;
    if height <= viewport_h {
        return -(viewport_h - height) / 2.0;
    }
    let last = len.saturating_sub(1);
    let selected = selected.min(last);
    let max = height - viewport_h;
    let blank = edge_blank.max(0.0);
    if selected == 0 {
        return -blank;
    }
    if selected == last {
        return max + blank;
    }
    let ideal = selected as f32 * row_height + row_height / 2.0 - viewport_h / 2.0;
    ideal.clamp(0.0, max)
}

/// Scroll offset that follows a selection move without recentering.
///
/// The focused row moves freely inside a central band. When it reaches the
/// band edge the list scrolls just enough to pin it there, so the row stays at
/// the same absolute screen position while the text slides underneath. At the
/// list ends the same rule applies to the edge blank: the row is pinned at the
/// edge position while the blank is used up, and only then is it released into
/// the band. A short list stays centered and the row simply moves through it.
#[allow(clippy::too_many_arguments)]
fn outline_follow_scroll(
    len: usize,
    previous: usize,
    selected: usize,
    viewport_h: u32,
    row_height: u32,
    edge_blank: f32,
    basis_scroll: f32,
    band_ratio: f32,
) -> f32 {
    let viewport_h = viewport_h as f32;
    let row_height = row_height.max(1) as f32;
    let height = len as f32 * row_height;
    if height <= viewport_h {
        return -(viewport_h - height) / 2.0;
    }
    let last = len.saturating_sub(1);
    let previous = previous.min(last) as f32;
    let selected = selected.min(last) as f32;
    let band = (viewport_h * band_ratio.clamp(0.0, 1.0)).max(0.0);
    let band_top = (viewport_h - band) / 2.0;
    let band_bottom = band_top + band;
    let blank = edge_blank.max(0.0);
    let flush_min = 0.0;
    let flush_max = height - viewport_h;
    let delta = (selected - previous) * row_height;
    let focus = previous * row_height + row_height / 2.0 - basis_scroll;
    // Where the band rule alone would put the selected row. When that target
    // lies outside the flush range the row belongs to the edge blank; only
    // then does the sticky rule apply. A long jump (Home/End) instead lands at
    // the far edge through the normal band rule.
    let band_target_top = selected * row_height + row_height / 2.0 - band_top;
    let band_target_bottom = selected * row_height + row_height / 2.0 - band_bottom;

    let mut in_edge_blank = false;
    let mut target = if focus < band_top && band_target_top < flush_min {
        // The row rests above the band with blank above the list. Keep it
        // there while the list slides and that blank is used up or restored.
        // The boundary is inclusive so reversing at the flush edge slides the
        // list back down and restores the blank instead of releasing the row.
        in_edge_blank = true;
        (basis_scroll + delta).clamp(-blank, flush_min)
    } else if focus > band_bottom && band_target_bottom > flush_max {
        // Mirror image at the bottom: keep the row in the bottom blank while
        // the list slides and the blank is used up or restored.
        in_edge_blank = true;
        (basis_scroll + delta).clamp(flush_max, flush_max + blank)
    } else {
        basis_scroll
    };

    // Pin the row to the band edge it is moving toward. Moving away from the
    // band is allowed, which is how the row leaves the edge blank; while the
    // row is in the blank the sticky rule above already decides the scroll.
    if !in_edge_blank {
        let moved_focus = selected * row_height + row_height / 2.0 - target;
        if delta > 0.0 && moved_focus > band_bottom {
            target += moved_focus - band_bottom;
        } else if delta < 0.0 && moved_focus < band_top {
            target += moved_focus - band_top;
        }
    }
    target.clamp(-blank, flush_max + blank)
}

/// Scroll limits for manual wheel movement. A tall list stops flush with the
/// panel at both ends; the elastic margin is reserved for focus-driven
/// scrolling so the wheel never parks the list in blank space.
fn outline_scroll_limits(len: usize, viewport_h: u32, row_height: u32) -> (f32, f32) {
    let viewport_h = viewport_h as f32;
    let row_height = row_height.max(1) as f32;
    let height = len as f32 * row_height;
    if height <= viewport_h {
        let centered = -(viewport_h - height) / 2.0;
        return (centered, centered);
    }
    (0.0, height - viewport_h)
}

/// Whether a rendered outline window covers the rows that `scroll` shows.
///
/// Blank space above the first rows and below the last ones is intentional, so
/// only the non-blank part of the viewport has to be inside the texture. This
/// decides whether an outline move can glide or must snap and wait for a new
/// window.
fn outline_window_covers(
    scroll: f32,
    viewport_h: u32,
    len: usize,
    row_height: u32,
    bitmap_start: usize,
    bitmap_rows: usize,
) -> bool {
    let row_height = row_height.max(1) as f32;
    let height = len as f32 * row_height;
    let top = bitmap_start as f32 * row_height;
    let bottom = top + bitmap_rows as f32 * row_height;
    let content_top = scroll.max(0.0);
    let content_bottom = (scroll + viewport_h as f32).min(height);
    content_top >= top && content_bottom <= bottom
}

/// Decide whether the outline actually needs a new bitmap window. The
/// returned window covers the viewport plus a margin, so even a window taller
/// than the old fixed 256-row request settles after one round trip.
fn outline_window_request(
    len: usize,
    scroll: f32,
    viewport_h: u32,
    row_height: u32,
    current_start: usize,
    current_rows: usize,
) -> Option<(usize, usize)> {
    if len == 0 {
        return None;
    }
    let row_height = row_height.max(1) as f32;
    let scroll = scroll.max(0.0);
    let viewport_rows = (viewport_h as f32 / row_height).ceil() as usize + 1;
    let first = (scroll / row_height).floor() as usize;
    let last = (((scroll + viewport_h as f32) / row_height).ceil() as usize).min(len);
    let current_end = current_start.saturating_add(current_rows).min(len);
    if current_rows > 0 && first >= current_start && last <= current_end {
        return None;
    }
    let start = first.saturating_sub(16).min(len - 1);
    let count = viewport_rows
        .saturating_add(64)
        .max(OUTLINE_WINDOW_MIN_ROWS)
        .min(len - start)
        .max(1);
    Some((start, count))
}

/// Index of the outline entry that contains `page`: the last entry whose
/// chapter starts at or before it. Returns `None` for pages before the first
/// chapter. Keeping this distinct from the selected entry means a page in the
/// middle of a chapter stays attached to that chapter instead of the next one.
fn outline_entry_for_page(outline: &[OutlineEntry], page: usize) -> Option<usize> {
    outline
        .iter()
        .rposition(|entry| matches!(entry.page, Some(entry_page) if entry_page <= page))
}

/// Bitmask state machine for navigating the edges of nested page ranges.
///
/// The same model applies to any hierarchy whose nodes have a first and last
/// item: outline chapters, search result groups, or the document itself.
///
/// One edge of a node. The values double as state bits: a reading position
/// already on an edge sets that bit, and a jump tests it with `&`.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Edge(u8);

impl Edge {
    const FIRST: Self = Self(1 << 0);
    const LAST: Self = Self(1 << 1);

    const fn bit(self) -> u8 {
        self.0
    }
}

/// Bit set of the edges the reading position already occupies.
#[derive(Clone, Copy, Default)]
struct EdgeState(u8);

impl EdgeState {
    fn at(page: usize, visible_last: usize, range: PageRange) -> Self {
        let mut bits = 0;
        if page <= range.first {
            bits |= Edge::FIRST.bit();
        }
        if visible_last >= range.last {
            bits |= Edge::LAST.bit();
        }
        Self(bits)
    }

    /// A jump to an occupied edge has no room left inside the node, so it
    /// climbs to the parent. A free edge is the target.
    fn occupied(self, edge: Edge) -> bool {
        self.0 & edge.bit() != 0
    }
}

/// Inclusive page range of one hierarchical node.
#[derive(Clone, Copy)]
struct PageRange {
    first: usize,
    last: usize,
}

impl PageRange {
    /// Page to focus so `edge` lands in view. A spread shows two pages, so its
    /// last edge is the second page: focus the page before it.
    fn focus(self, edge: Edge, visible_pages: usize) -> usize {
        if edge == Edge::FIRST {
            self.first
        } else if visible_pages > 1 {
            self.last.saturating_sub(1).max(self.first)
        } else {
            self.last
        }
    }
}

/// Parent of an outline entry: the nearest earlier entry one level up.
fn outline_parent_index(outline: &[OutlineEntry], index: usize) -> Option<usize> {
    let depth = outline.get(index)?.depth;
    outline[..index]
        .iter()
        .rposition(|entry| entry.depth < depth)
}

/// Stable key for an outline entry: its ancestor index path (`0/2/1`).
///
/// Page numbers shift when a reflowable document is laid out at another size,
/// but the table of contents keeps its order, so the index path survives a
/// reflow and a restart. Keys carry no spaces, which keeps the progress file
/// line-oriented.
fn outline_key(outline: &[OutlineEntry], index: usize) -> String {
    if index >= outline.len() {
        return String::new();
    }
    let mut path = vec![index];
    let mut parent = outline_parent_index(outline, index);
    while let Some(current) = parent {
        path.push(current);
        parent = outline_parent_index(outline, current);
    }
    path.reverse();
    path.iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join("/")
}

/// First page of the node at `index`. A node without its own destination
/// starts where its first descendant starts.
fn outline_node_first_page(outline: &[OutlineEntry], index: usize) -> Option<usize> {
    let entry = outline.get(index)?;
    entry.page.or_else(|| {
        outline[index + 1..]
            .iter()
            .take_while(|candidate| candidate.depth > entry.depth)
            .find_map(|candidate| candidate.page)
    })
}

/// First page of the node that follows `index`'s subtree, if the outline has
/// one. Nodes without a destination defer to the next destination in document
/// order, so the boundary still advances.
fn outline_next_node_first_page(outline: &[OutlineEntry], index: usize) -> Option<usize> {
    let depth = outline.get(index)?.depth;
    let rest = &outline[index + 1..];
    let next = rest.iter().position(|entry| entry.depth <= depth)?;
    let next = index + 1 + next;
    outline_node_first_page(outline, next)
        .or_else(|| outline[next + 1..].iter().find_map(|entry| entry.page))
}

/// Inclusive page range of the node at `index`. The node owns pages up to the
/// page before the next node starts, or to the end of the document.
fn outline_node_range(
    outline: &[OutlineEntry],
    index: usize,
    page_count: usize,
) -> Option<PageRange> {
    let first = outline_node_first_page(outline, index)?.min(page_count);
    let last = match outline_next_node_first_page(outline, index) {
        Some(next) => next.saturating_sub(1),
        None => page_count,
    };
    Some(PageRange {
        first,
        last: last.min(page_count).max(first),
    })
}

/// Page to focus for a jump to `edge` at `page`.
///
/// The outline is a chain of nested page ranges. The reading position sets the
/// bits of the edges it already occupies; a jump to a free bit lands on that
/// edge, and a jump to an occupied bit climbs to the parent range and repeats.
/// The document itself is the final range.
///
/// `visible_pages` is the number of pages the paged layout shows at once;
/// scroll mode passes 1 because only the top page is the reading position.
fn outline_edge_target(
    outline: &[OutlineEntry],
    page: usize,
    page_count: Option<usize>,
    edge: Edge,
    visible_pages: usize,
) -> Option<usize> {
    let visible_pages = visible_pages.max(1);
    let visible_last = page.saturating_add(visible_pages - 1);
    // A first-page jump never needs the real document length: bounding the
    // last node at `page` still decides whether its first edge is occupied.
    let count = if edge == Edge::FIRST {
        page_count.unwrap_or(page.max(1)).max(1)
    } else {
        page_count?.max(1)
    };
    let mut index = outline_entry_for_page(outline, page);
    while let Some(current) = index {
        if let Some(range) = outline_node_range(outline, current, count) {
            if !EdgeState::at(page, visible_last, range).occupied(edge) {
                return Some(range.focus(edge, visible_pages));
            }
        }
        index = outline_parent_index(outline, current);
    }
    let root = PageRange {
        first: 1,
        last: count,
    };
    if EdgeState::at(page, visible_last, root).occupied(edge) {
        None
    } else {
        Some(root.focus(edge, visible_pages))
    }
}

/// Entry to highlight when the outline opens. Pages before the first chapter
/// select the first chapter, whose own page is then the navigation target.
fn outline_selection_for_page(outline: &[OutlineEntry], page: usize) -> usize {
    outline_entry_for_page(outline, page)
        .or_else(|| outline.iter().position(|entry| entry.page.is_some()))
        .unwrap_or(0)
}

/// Page to show for an outline entry.
///
/// Priority: the page where the outline opened (for the entry that contains
/// it), then the position remembered for this section, then the entry's own
/// destination. Entries without their own page fall back to their first
/// descendant, so a structural heading is still navigable.
fn outline_target_page(
    outline: &[OutlineEntry],
    index: usize,
    origin_entry: Option<usize>,
    origin_page: Option<usize>,
    section_page: Option<usize>,
    page_count: Option<usize>,
) -> Option<usize> {
    if origin_entry == Some(index) {
        if let Some(origin) = origin_page {
            return Some(origin);
        }
    }
    if let Some(page) = section_page {
        return Some(clamp_outline_page(outline, index, page, page_count));
    }
    outline.get(index).and_then(|entry| {
        entry
            .page
            .or_else(|| outline_node_first_page(outline, index))
    })
}

/// Keep a remembered section position inside that section's page range.
/// A reflow changes the page count, so a stored page can point past the end
/// of its section even after proportional scaling; clamping keeps a stale
/// mark from jumping into a later chapter.
fn clamp_outline_page(
    outline: &[OutlineEntry],
    index: usize,
    page: usize,
    page_count: Option<usize>,
) -> usize {
    let Some(range) = outline_node_range(outline, index, page_count.unwrap_or(usize::MAX)) else {
        return page.max(1);
    };
    page.max(range.first).min(range.last)
}

/// Live previews are cheap at fit-page scale. At an explicit zoom the page
/// bitmap can already be huge, so only preview while it stays modest.
fn outline_preview_allowed(fit: Fit, bitmap: Option<&PageBitmap>) -> bool {
    match fit {
        Fit::Page => true,
        Fit::None => bitmap.is_some_and(|bitmap| {
            u64::from(bitmap.width) * u64::from(bitmap.height) <= OUTLINE_PREVIEW_MAX_PIXELS
        }),
    }
}

fn page_left_offset(viewport: (u32, u32), content_left: i32, page_width: u32) -> i32 {
    let content_w = (viewport.0 as i32 - content_left).max(1);
    content_left + ((content_w - page_width as i32) as f32 / 2.0).round() as i32
}

/// Whether a viewport update already ends the resize preview. At an explicit
/// zoom the worker intentionally keeps the current bitmap, and an unchanged
/// viewport produces no new render either way.
fn resize_preview_done(fit: Fit, unchanged: bool) -> bool {
    unchanged || fit == Fit::None
}

/// Slot of the current page in the rendered strip. Pages can be
/// non-contiguous when blank reflow pages are filtered out, so this must not
/// be computed from the page-number difference.
fn window_index_for(pages: &[usize], page: usize) -> usize {
    pages
        .iter()
        .position(|&candidate| candidate == page)
        .unwrap_or(0)
}

/// Page-order index drawn at visual slot `slot`. Right-to-left spreads put the
/// first page on the right, so slots run backwards through the strip.
fn page_index_for_slot(len: usize, slot: usize, right_to_left: bool) -> Option<usize> {
    if slot >= len {
        None
    } else if right_to_left {
        Some(len - 1 - slot)
    } else {
        Some(slot)
    }
}

/// Visual slot at the left edge of the spread whose first page is at
/// page-order `index`. A right-to-left spread draws that page on the right and
/// its successor on the left.
fn spread_left_slot(len: usize, index: usize, right_to_left: bool) -> usize {
    if !right_to_left || len == 0 {
        return index.min(len.saturating_sub(1));
    }
    let visible = len.saturating_sub(index).min(2);
    len.saturating_sub(index + visible)
}

/// Width of the spread starting at visual slot `index`: one page, or two pages
/// plus the gutter when `visible` says a second page is on screen.
fn spread_width_for_index(
    page_widths: &[u32],
    gap: u32,
    index: usize,
    right_to_left: bool,
    visible: usize,
) -> u32 {
    let len = page_widths.len();
    let Some(&first) =
        page_index_for_slot(len, index, right_to_left).and_then(|slot| page_widths.get(slot))
    else {
        return 0;
    };
    if visible < 2 {
        return first;
    }
    match page_index_for_slot(len, index + 1, right_to_left).and_then(|slot| page_widths.get(slot))
    {
        Some(&second) => first.saturating_add(second).saturating_add(gap),
        None => first,
    }
}

/// Left edge of visual slot `index` in the spread strip.
fn spread_offset_for(page_widths: &[u32], gap: u32, index: usize, right_to_left: bool) -> f32 {
    let len = page_widths.len();
    let mut offset = 0u64;
    if right_to_left {
        // Slots before `index` are the last `index` pages in reading order.
        for width in page_widths.iter().skip(len.saturating_sub(index)) {
            offset += *width as u64 + gap as u64;
        }
    } else {
        for width in page_widths.iter().take(index.min(len)) {
            offset += *width as u64 + gap as u64;
        }
    }
    offset as f32
}

/// Decide whether the rendered scroll window should slide to keep lookahead in
/// the direction of travel. Returns how many pages to render above the anchor.
/// Returning `None` when the window would not move prevents a request loop at
/// the start or end of the document and at the texture-size limit.
fn scroll_prefetch_before(
    pages: &[usize],
    anchor: usize,
    direction: i32,
    page_count: Option<usize>,
) -> Option<usize> {
    if pages.len() < 2 {
        return None;
    }
    let index = pages.iter().position(|&page| page == anchor)?;
    let last = pages.len() - 1;
    let current_start = pages.first().copied().unwrap_or(1).saturating_sub(1);
    let count = page_count.unwrap_or(usize::MAX);
    let can_go_forward = pages.last().copied().unwrap_or(0) < count;
    let can_go_backward = pages.first().copied().unwrap_or(1) > 1;
    let window_start = |before: usize| anchor.max(1).saturating_sub(1).saturating_sub(before);
    if direction >= 0 {
        // One page of lookahead is enough to hide the next render.
        (can_go_forward && index + 1 >= last && window_start(1) > current_start).then_some(1)
    } else {
        // Moving up keeps two pages above the anchor, still one below it.
        (can_go_backward && index == 0 && window_start(2) < current_start).then_some(2)
    }
}

/// Bottom edge of a page inside a vertical scroll strip, used when the next
/// page's offset is unavailable (the last page of the strip).
fn page_offsets_end(offsets: &[u32], heights: &[u32], index: usize) -> u32 {
    let offset = offsets.get(index).copied().unwrap_or(0);
    let height = heights.get(index).copied().unwrap_or(0);
    offset.saturating_add(height)
}

#[cfg(test)]
fn page_point_at_viewport_center(
    viewport: (u32, u32),
    content_left: i32,
    page: (u32, u32),
    scroll: (f32, f32),
) -> (f32, f32) {
    let content_w = (viewport.0 as i32 - content_left).max(1) as f32;
    page_point_at_screen(
        viewport,
        content_left,
        page,
        scroll,
        (
            content_left as f32 + content_w / 2.0,
            viewport.1 as f32 / 2.0,
        ),
    )
}

#[cfg(test)]
fn page_point_at_screen(
    viewport: (u32, u32),
    content_left: i32,
    page: (u32, u32),
    scroll: (f32, f32),
    screen: (f32, f32),
) -> (f32, f32) {
    let origin_x = page_left_offset(viewport, content_left, page.0) as f32 - scroll.0;
    let origin_y = MARGIN as f32 - scroll.1;
    (
        (screen.0 - origin_x) / page.0.max(1) as f32,
        (screen.1 - origin_y) / page.1.max(1) as f32,
    )
}

#[cfg(test)]
fn scroll_for_page_point(
    viewport: (u32, u32),
    content_left: i32,
    page: (u32, u32),
    point: (f32, f32),
) -> (f32, f32) {
    let content_w = (viewport.0 as i32 - content_left).max(1) as f32;
    scroll_for_page_point_at_screen(
        viewport,
        content_left,
        page,
        point,
        (
            content_left as f32 + content_w / 2.0,
            viewport.1 as f32 / 2.0,
        ),
    )
}

#[cfg(test)]
fn scroll_for_page_point_at_screen(
    viewport: (u32, u32),
    content_left: i32,
    page: (u32, u32),
    point: (f32, f32),
    screen: (f32, f32),
) -> (f32, f32) {
    let left = page_left_offset(viewport, content_left, page.0) as f32;
    (
        left + point.0 * page.0.max(1) as f32 - screen.0,
        MARGIN as f32 + point.1 * page.1.max(1) as f32 - screen.1,
    )
}

/// The effective reading styles and the UI theme derived from them.
struct Styles {
    /// The stylesheet passed to MuPDF as user CSS.
    css: Option<String>,
    theme: Theme,
    /// True when the CSS names no colors, so the UI keeps following the
    /// rendered page background instead of pinning a palette.
    follow_document_theme: bool,
    /// Whether MuPDF should apply the document's own stylesheet.
    document_css: bool,
    /// Primary face for UI text and glyph fallback.
    font_family: Option<String>,
}

/// Compose the stylesheet the reader actually applies from its sidecar.
///
/// The sidecar is sanitized before MuPDF sees it and the theme is derived from
/// the sanitized result. By default its rules overlay the document's own CSS;
/// the first-line replacement marker turns the document CSS off. A sidecar
/// with no usable rules is a placeholder: no user CSS is applied and the
/// document CSS stays enabled. Without a sidecar (missing or unusable), only
/// the document CSS is used; the legacy config CSS is never a fallback.
fn configured_styles(sidecar: Option<&str>) -> Styles {
    let Some(sidecar) = sidecar else {
        return document_only_styles();
    };
    let replaces_document_css = sidecar::replaces_document_css(sidecar);
    let sheet = css::StyleSheet::parse(sidecar);
    let safe = sheet.safe_css();
    if safe.trim().is_empty() {
        return document_only_styles();
    }
    let applied = css::StyleSheet::parse(&safe);
    let (theme, has_colors) = Theme::from_sheet(&applied);
    Styles {
        css: Some(safe),
        theme,
        follow_document_theme: !has_colors,
        document_css: !replaces_document_css,
        font_family: applied.font_family(),
    }
}

/// The effective styles when only the document's own CSS applies.
fn document_only_styles() -> Styles {
    Styles {
        css: None,
        theme: Theme::html_default(),
        follow_document_theme: true,
        document_css: true,
        font_family: None,
    }
}

/// The initial sidecar content for a document that has none.
///
/// The legacy config CSS and the optional eye-comfort palette are composed
/// exactly as the old pipeline did, then sanitized so the generated file only
/// contains rules MuPDF can apply. The header explains that the file is now
/// user-owned. The replacement marker is deliberately absent, so the default
/// is to overlay the document's own CSS.
fn seed_sidecar_css(config: &Config) -> String {
    let mut source = config.reflowable_css();
    if config.perfect_palette.enable {
        let theme = Theme::from_css(source.as_deref());
        let palette = palette::tune(theme, config.perfect_palette.options());
        let tuned = palette::css(&palette);
        source = Some(match source {
            Some(user) => format!("{user}\n{tuned}"),
            None => tuned,
        });
    }

    let mut css = String::from(
        "/* MuReader sidecar stylesheet.\n\
         *\n\
         * Generated on first open from the legacy config CSS and palette, then\n\
         * owned by you. Edit this file directly; config.toml no longer styles\n\
         * documents. These rules are applied on top of the document's own CSS.\n\
         * The first-line marker documented in README.md replaces the document\n\
         * CSS instead. Delete this file to regenerate it on the next open.\n\
         */\n",
    );
    if let Some(source) = source {
        let safe = css::StyleSheet::parse(&source).safe_css();
        if !safe.trim().is_empty() {
            css.push_str(&safe);
        }
    }
    css
}

fn run(path: Option<PathBuf>) -> Result<(), Box<dyn Error>> {
    let config: Config = config::load();
    let path = match path {
        Some(path) => path,
        None => {
            let Some(path) = startup::pick_document() else {
                return Ok(());
            };
            path
        }
    };
    let sidecar = match sidecar::load(&path) {
        None => None,
        Some(sidecar::Loaded::Present(css)) => Some(css),
        Some(sidecar::Loaded::Failed) => None,
        Some(sidecar::Loaded::Missing(sidecar_path)) => {
            let seed = seed_sidecar_css(&config);
            match sidecar::write_path(&sidecar_path, &seed) {
                Ok(()) => {
                    eprintln!("MuReader: wrote sidecar CSS to {}", sidecar_path.display());
                }
                Err(error) => eprintln!(
                    "MuReader: cannot write sidecar CSS {}: {error}",
                    sidecar_path.display()
                ),
            }
            Some(seed)
        }
    };
    let styles = configured_styles(sidecar.as_deref());
    let family = styles.font_family.clone();
    // Only the bundled faces are loaded before the first frame; scanning the
    // system font directories happens in the background while the loading
    // card is already on screen.
    let fonts = Arc::new(FontCatalog::bundled()?);
    mupdf::set_font_loader(EpubFontLoader::new(fonts.clone()));
    let keymap = Keymap::new(&config.keys);

    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let font_proxy = proxy.clone();
    std::thread::spawn(move || {
        let result = FontCatalog::new(family.as_deref()).map(Arc::new);
        let _ = font_proxy.send_event(UserEvent::Fonts(result));
    });
    let mut app = App::new(
        path,
        proxy,
        fonts,
        keymap,
        styles,
        config.reflowable.pretty,
        Duration::from_millis(config.animation.page_turn_ms),
        Duration::from_millis(config.animation.window_fit_ms),
        config.reading.spread_turn(),
        config.progress.max_documents,
    );
    event_loop.run_app(&mut app)?;
    Ok(())
}

fn main() {
    // Validate the command line before detaching so usage errors still reach
    // the invoking shell with a non-zero status.
    let path = match startup::document_path() {
        Ok(path) => path,
        Err(e) => {
            eprintln!("{TITLE}: {e}");
            std::process::exit(2);
        }
    };
    if let Err(e) = startup::detach() {
        eprintln!("{TITLE}: detach failed: {e}");
        std::process::exit(1);
    }
    if let Err(e) = run(path) {
        eprintln!("{TITLE}: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1.0e-4
    }

    #[test]
    fn navigation_history_roundtrips_destination_jumps() {
        let mut history = NavigationHistory::default();
        history.record(3);
        assert_eq!(history.go_back(9), Some(3));
        assert_eq!(history.go_back(3), None);
        assert_eq!(history.go_forward(3), Some(9));
        assert_eq!(history.go_forward(9), None);

        // A new jump replaces the forward branch, like a browser.
        history.record(3);
        history.record(12);
        assert_eq!(history.go_back(20), Some(12));
        history.record(30);
        assert_eq!(history.go_forward(30), None);
    }

    #[test]
    fn paged_swipe_turns_one_page_per_horizontal_gesture() {
        let ms = Duration::from_millis;
        let t = Instant::now();

        // Vertical wheel and trackpad motion does nothing in a paged spread.
        let mut swipe = PagedSwipe::default();
        assert_eq!(swipe.push(0.0, 40.0, false, t), None);
        assert_eq!(swipe.push(4.0, 40.0, false, t), None);
        assert_eq!(swipe.push(0.0, -40.0, true, t), None);

        // A sideways trackpad swipe accumulates a little, then turns a page.
        // Swiping left (negative content movement) reveals the next page.
        assert_eq!(swipe.push(-10.0, 0.0, false, t), None);
        assert_eq!(swipe.push(-10.0, 0.0, false, t + ms(16)), None);
        assert_eq!(
            swipe.push(-10.0, 0.0, false, t + ms(32)),
            Some(PagedSwipeStep::Next)
        );
        // The rest of the same gesture, including its momentum tail, is spent.
        assert_eq!(swipe.push(-80.0, 0.0, false, t + ms(48)), None);
        assert_eq!(swipe.push(-40.0, 0.0, false, t + ms(64)), None);

        // A pause starts a new gesture, which can turn again.
        assert_eq!(
            swipe.push(30.0, 0.0, false, t + ms(300)),
            Some(PagedSwipeStep::Prev)
        );

        // Two separate short flicks do not add up into one turn: each gesture
        // must reach the threshold on its own.
        let mut swipe = PagedSwipe::default();
        assert_eq!(swipe.push(-10.0, 0.0, false, t), None);
        assert_eq!(swipe.push(-10.0, 0.0, false, t + ms(300)), None);
        assert_eq!(swipe.push(-10.0, 0.0, false, t + ms(316)), None);
        assert_eq!(
            swipe.push(-10.0, 0.0, false, t + ms(332)),
            Some(PagedSwipeStep::Next)
        );

        // A discrete wheel notch is already deliberate and turns at once.
        assert_eq!(
            swipe.push(-60.0, 0.0, true, t + ms(340)),
            Some(PagedSwipeStep::Next)
        );

        // Diagonal jitter is neither a vertical scroll nor a page turn.
        let mut swipe = PagedSwipe::default();
        assert_eq!(swipe.push(10.0, 10.0, false, t), None);

        // A clearly vertical event discards horizontal distance gathered so
        // far, so the two axes cannot combine into a turn.
        assert_eq!(swipe.push(20.0, 0.0, false, t + ms(16)), None);
        assert_eq!(swipe.push(0.0, 40.0, false, t + ms(32)), None);
        assert_eq!(swipe.push(10.0, 0.0, false, t + ms(48)), None);
    }

    #[test]
    fn external_links_reject_unsafe_schemes() {
        assert!(open_external("javascript:alert(1)").is_err());
        assert!(open_external("file:///etc/passwd").is_err());
        assert!(open_external("not-a-uri").is_err());
    }

    #[test]
    fn missing_sidecar_uses_only_document_css() {
        let styles = configured_styles(None);
        assert_eq!(styles.css, None);
        assert!(styles.document_css);
        assert!(styles.follow_document_theme);
        assert_eq!(styles.theme, Theme::html_default());
        assert_eq!(styles.font_family, None);
    }

    #[test]
    fn sidecar_overlays_document_css_by_default() {
        let sidecar = r#"
            body {
                background: #101820;
                color: #f0e6d2;
                font-family: "Sidecar Face", serif;
                transform: rotate(90deg);
            }
            @media print { body { color: red; } }
        "#;
        let styles = configured_styles(Some(sidecar));
        let css = styles.css.unwrap();
        assert!(css.contains("background: #101820;"));
        assert!(css.contains("font-family: \"Sidecar Face\", serif;"));
        assert!(!css.contains("transform"));
        assert!(!css.contains("@media"));
        assert!(
            styles.document_css,
            "a sidecar overlays the document CSS by default"
        );
        assert!(!styles.follow_document_theme);
        assert_eq!(styles.font_family.as_deref(), Some("Sidecar Face"));
        assert_eq!(styles.theme, Theme::from_css(Some(&css)));
    }

    #[test]
    fn replace_marker_turns_off_document_css() {
        let sidecar = format!(
            "{}\nbody {{ background: #101820; color: #f0e6d2; }}\n",
            sidecar::REPLACE_DOCUMENT_CSS_MARKER
        );
        let styles = configured_styles(Some(sidecar.as_str()));
        assert!(styles.css.is_some());
        assert!(!styles.document_css);
    }

    #[test]
    fn marker_after_the_first_line_does_not_replace_document_css() {
        let sidecar = format!(
            "body {{ color: #f0e6d2; }}\n{}\n",
            sidecar::REPLACE_DOCUMENT_CSS_MARKER
        );
        let styles = configured_styles(Some(sidecar.as_str()));
        assert!(styles.css.is_some());
        assert!(styles.document_css);
    }

    #[test]
    fn placeholder_sidecar_keeps_document_css_and_follows_document() {
        let styles = configured_styles(Some("/* nothing here yet */\n"));
        assert_eq!(styles.css, None);
        assert!(styles.document_css);
        assert!(styles.follow_document_theme);
        assert_eq!(styles.theme, Theme::html_default());
        assert_eq!(styles.font_family, None);
    }

    #[test]
    fn sidecar_without_colors_follows_the_document() {
        let styles = configured_styles(Some("body { line-height: 1.5; }"));
        assert!(styles.follow_document_theme);
        assert!(styles.document_css);
        assert_eq!(
            styles.css.as_deref(),
            Some("body {\n    line-height: 1.5;\n}\n")
        );
    }

    #[test]
    fn seed_sidecar_migrates_legacy_css_and_palette() {
        let mut config = Config::default();
        config.reflowable.css = Some(
            "body { background: #f2e8d5; color: #3a2e24; transform: rotate(1deg); }".to_string(),
        );
        config.perfect_palette.enable = true;
        let seed = seed_sidecar_css(&config);
        assert!(seed.starts_with("/* MuReader sidecar stylesheet."));
        assert!(!sidecar::replaces_document_css(&seed));
        assert!(seed.contains("background: #f2e8d5;"));
        assert!(seed.contains("--mureader-palette-0"));
        assert!(!seed.contains("transform"));
        let user = seed.find("background: #f2e8d5;").unwrap();
        let tuned = seed.find("--mureader-palette-0").unwrap();
        assert!(user < tuned, "the tuned palette must follow the legacy CSS");

        let styles = configured_styles(Some(seed.as_str()));
        assert!(styles.document_css);
        assert!(!styles.follow_document_theme);
    }

    #[test]
    fn seed_sidecar_without_legacy_styles_is_a_placeholder() {
        let config = Config::default();
        let seed = seed_sidecar_css(&config);
        assert!(seed.starts_with("/* MuReader sidecar stylesheet."));
        let styles = configured_styles(Some(seed.as_str()));
        assert_eq!(styles.css, None);
        assert!(styles.document_css);
        assert!(styles.follow_document_theme);
    }

    #[test]
    fn seed_sidecar_keeps_font_family_for_ui_text() {
        let mut config = Config::default();
        config.reflowable.css = Some("body { font-family: 'Noto Serif', serif; }".to_string());
        let seed = seed_sidecar_css(&config);
        let styles = configured_styles(Some(seed.as_str()));
        assert_eq!(styles.font_family.as_deref(), Some("Noto Serif"));
        assert!(styles.follow_document_theme);
    }

    #[test]
    fn scroll_prefetch_slides_only_when_a_new_window_is_possible() {
        // Downward: anchor is the third page, so one page of lookahead remains.
        assert_eq!(
            scroll_prefetch_before(&[10, 11, 12, 13], 12, 1, Some(200)),
            Some(1)
        );
        // Anchor in the middle already has two pages ahead.
        assert_eq!(
            scroll_prefetch_before(&[10, 11, 12, 13], 11, 1, Some(200)),
            None
        );
        // Nothing ahead at the end of the document.
        assert_eq!(
            scroll_prefetch_before(&[197, 198, 199, 200], 199, 1, Some(200)),
            None
        );
        // Upward: anchor at the top edge slides two pages behind it.
        assert_eq!(
            scroll_prefetch_before(&[10, 11, 12, 13], 10, -1, Some(200)),
            Some(2)
        );
        // Nothing behind at the start of the document.
        assert_eq!(
            scroll_prefetch_before(&[1, 2, 3, 4], 1, -1, Some(200)),
            None
        );
        // A three-page zoom strip must not loop after sliding.
        assert_eq!(
            scroll_prefetch_before(&[10, 11, 12], 12, 1, Some(200)),
            Some(1)
        );
        assert_eq!(
            scroll_prefetch_before(&[11, 12, 13], 12, 1, Some(200)),
            None
        );
        // An anchor outside the window is the caller's stale-strip case.
        assert_eq!(
            scroll_prefetch_before(&[10, 11, 12, 13], 20, 1, Some(200)),
            None
        );
    }

    #[test]
    fn interpolated_book_color_can_drive_theme_and_palette() {
        // `book_color` is isolated from both mechanisms, but its result is an
        // ordinary color: the UI can derive a theme from it, and the optional
        // eye-comfort palette can then tune that theme.
        let samples = [
            (0.05, 0x00f2_e8d5),
            (0.35, 0x00f4_ead8),
            (0.65, 0x00f1_e7d4),
            (0.95, 0x00f3_e9d6),
        ];
        let background = book_color::soft_color(&samples);
        let theme = Theme::from_document(background);
        assert_eq!(theme.window, background);

        let mut config = Config::default();
        config.perfect_palette.enable = true;
        let palette = palette::tune(theme, config.perfect_palette.options());
        assert!(!palette::css(&palette).is_empty());
    }

    #[test]
    fn seed_sidecar_appends_the_tuned_palette_after_legacy_css() {
        let mut config = Config::default();
        config.reflowable.css = Some("body { background: #f2e8d5; color: #3a2e24; }".to_string());
        config.perfect_palette.enable = true;
        let seed = seed_sidecar_css(&config);
        let user = seed.find("background: #f2e8d5;").unwrap();
        let tuned = seed.find("--mureader-palette-0").unwrap();
        assert!(user < tuned, "the tuned palette must follow the user CSS");
        assert!(
            !config
                .reflowable_css()
                .unwrap()
                .contains("--mureader-palette"),
            "the legacy config CSS stays exactly the user's stylesheet"
        );
        let styles = configured_styles(Some(seed.as_str()));
        assert_ne!(
            styles.theme,
            Theme::from_css(config.reflowable_css().as_deref()),
            "the UI theme follows the tuned palette in the sidecar"
        );
    }

    #[test]
    fn command_catalog_has_distinct_actions() {
        let mut seen = std::collections::HashSet::new();
        for command in COMMANDS {
            assert!(
                seen.insert(command.action),
                "duplicate command action {:?}",
                command.action
            );
            assert!(!command.label.is_empty());
        }
        assert!(!COMMANDS.is_empty());
    }

    #[test]
    fn modifier_presses_are_not_treated_as_commands() {
        for name in [
            NamedKey::Shift,
            NamedKey::Control,
            NamedKey::Alt,
            NamedKey::Super,
            NamedKey::CapsLock,
        ] {
            assert!(is_modifier_key(Key::<&str>::Named(name)));
        }
        assert!(!is_modifier_key(Key::<&str>::Character("g")));
        assert!(!is_modifier_key(Key::<&str>::Named(NamedKey::Escape)));
    }

    #[test]
    fn loading_name_is_truncated_by_display_width() {
        assert_eq!(truncate_display("short.epub", 40), "short.epub");
        let cjk = truncate_display("小王子.epub", 6);
        assert!(cjk.ends_with('…'));
        assert!(cjk.chars().map(display_units).sum::<usize>() <= 6);
        let long = truncate_display("a-very-long-document-name.pdf", 12);
        assert!(long.ends_with('…'));
        assert!(long.chars().map(display_units).sum::<usize>() <= 12);
    }

    #[test]
    fn command_menu_rows_fit_the_window() {
        let count = COMMANDS.len();
        assert_eq!(menu_visible_rows(900, count), count);
        let small = menu_visible_rows(240, count);
        assert!(small >= 1 && small < count);
        assert_eq!(menu_visible_rows(0, count), 1);
        assert_eq!(menu_visible_rows(900, 3), 3);
    }

    #[test]
    fn list_navigation_wraps_at_both_ends() {
        assert_eq!(wrap_index(4, 1, 5), 0);
        assert_eq!(wrap_index(0, -1, 5), 4);
        assert_eq!(wrap_index(0, 10, 5), 0);
        assert_eq!(wrap_index(4, -10, 5), 4);
        assert_eq!(wrap_index(0, 1, 1), 0);
        assert_eq!(wrap_index(3, 1, 0), 0);
    }

    #[test]
    fn scroll_offsets_wrap_at_both_ends() {
        assert_eq!(wrap_scroll(3, 1, 3), 0);
        assert_eq!(wrap_scroll(0, -1, 3), 3);
        assert_eq!(wrap_scroll(2, 2, 3), 0);
        assert_eq!(wrap_scroll(1, 0, 3), 1);
        assert_eq!(wrap_scroll(5, 1, 0), 0);
    }

    #[test]
    fn menu_selection_scrolls_into_view() {
        let mut menu = CommandMenu {
            selected: 12,
            scroll: 0,
            rows: 5,
            columns: 1,
            echo: None,
            dirty: false,
            bitmap: None,
            revision: 0,
        };
        scroll_menu_to_selection(&mut menu, 20);
        assert!(menu.scroll <= menu.selected && menu.selected < menu.scroll + menu.rows);

        menu.selected = 0;
        scroll_menu_to_selection(&mut menu, 20);
        assert_eq!(menu.scroll, 0);
    }

    #[test]
    fn outline_window_covers_tall_viewports_and_settles() {
        // More rows than a fixed 256-row window; the request must still cover
        // the viewport so the next response does not re-request forever.
        let (start, count) =
            outline_window_request(1000, 0.0, 10_000, OUTLINE_ROW_HEIGHT, 0, 0).unwrap();
        assert_eq!(start, 0);
        assert!(count > 256);
        assert_eq!(
            outline_window_request(1000, 0.0, 10_000, OUTLINE_ROW_HEIGHT, start, count),
            None
        );
    }

    #[test]
    fn outline_window_follows_scrolling() {
        let (start, count) =
            outline_window_request(1000, 10_000.0, 900, OUTLINE_ROW_HEIGHT, 0, 256).unwrap();
        assert_eq!(start, 341);
        assert_eq!(
            outline_window_request(1000, 10_000.0, 900, OUTLINE_ROW_HEIGHT, start, count),
            None
        );
    }

    #[test]
    fn outline_window_clamps_at_the_end() {
        let (start, count) =
            outline_window_request(10, 0.0, 900, OUTLINE_ROW_HEIGHT, 0, 0).unwrap();
        assert_eq!((start, count), (0, 10));
        assert_eq!(
            outline_window_request(10, 0.0, 900, OUTLINE_ROW_HEIGHT, start, count),
            None
        );
    }

    #[test]
    fn short_outline_is_centered_as_a_whole() {
        let row = OUTLINE_ROW_HEIGHT;
        let viewport = 900;
        let len = 5;
        let height = len as f32 * row as f32;
        let centered = -(viewport as f32 - height) / 2.0;
        for selected in 0..len {
            assert!(close(
                outline_centered_scroll(len, selected, viewport, row, 100.0),
                centered
            ));
        }
        // A short list cannot scroll; the wheel keeps it centered.
        assert_eq!(
            outline_scroll_limits(len, viewport, row),
            (centered, centered)
        );
    }

    #[test]
    fn tall_outline_rests_flush_and_uses_a_small_elastic_margin() {
        let row = OUTLINE_ROW_HEIGHT;
        let viewport = 10 * row;
        let len = 100;
        let blank = 100.0;
        let center = |selected: usize| {
            selected as f32 * row as f32 + row as f32 / 2.0 - viewport as f32 / 2.0
        };

        // The first row pulls the list past the top edge, but only by the
        // elastic margin, not half a viewport.
        assert!(close(
            outline_centered_scroll(len, 0, viewport, row, blank),
            -blank
        ));
        assert!(outline_centered_scroll(len, 0, viewport, row, blank) > center(0));

        // Moving to the second row lets the list rest flush at the top.
        assert_eq!(outline_centered_scroll(len, 1, viewport, row, blank), 0.0);

        // A middle row still centers normally.
        assert!(close(
            outline_centered_scroll(len, 50, viewport, row, blank),
            center(50)
        ));

        // The last row uses the same margin below the list; the row before it
        // rests flush at the bottom.
        let last = len - 1;
        let (min, max) = outline_scroll_limits(len, viewport, row);
        assert_eq!(min, 0.0);
        assert!(close(max, len as f32 * row as f32 - viewport as f32));
        assert!(close(
            outline_centered_scroll(len, last - 1, viewport, row, blank),
            max
        ));
        assert!(close(
            outline_centered_scroll(len, last, viewport, row, blank),
            max + blank
        ));
    }

    #[test]
    fn outline_focus_moves_inside_the_band_without_scrolling() {
        let row = OUTLINE_ROW_HEIGHT;
        let viewport = 30 * row;
        let len = 100;
        let blank = 100.0;
        let band = OUTLINE_FOCUS_BAND_RATIO;
        // Row 50 sits in the middle of the viewport, inside the band.
        let scroll = 50.0 * row as f32 + row as f32 / 2.0 - viewport as f32 / 2.0;
        let down = outline_follow_scroll(len, 50, 51, viewport, row, blank, scroll, band);
        assert!(close(down, scroll), "focus should move, not the list");
        let up = outline_follow_scroll(len, 50, 49, viewport, row, blank, scroll, band);
        assert!(close(up, scroll));
    }

    #[test]
    fn outline_focus_pins_at_the_band_edge_while_the_list_scrolls() {
        let row = OUTLINE_ROW_HEIGHT;
        let viewport = 30 * row;
        let len = 100;
        let blank = 100.0;
        let band = OUTLINE_FOCUS_BAND_RATIO;
        let top = (viewport as f32 - viewport as f32 * band) / 2.0;
        let bottom = top + viewport as f32 * band;
        let focus =
            |selected: usize, scroll: f32| selected as f32 * row as f32 + row as f32 / 2.0 - scroll;

        // Start with row 50 pinned to the bottom of the band.
        let scroll = 50.0 * row as f32 + row as f32 / 2.0 - bottom;
        let target = outline_follow_scroll(len, 50, 51, viewport, row, blank, scroll, band);
        assert!(close(target, scroll + row as f32));
        assert!(close(focus(51, target), bottom), "focus stays put");

        // Moving back up releases it from the edge into the band without
        // scrolling the list: a cursor move, not a view move.
        let back = outline_follow_scroll(len, 51, 50, viewport, row, blank, target, band);
        assert!(close(back, target));
        assert!(close(focus(50, back), bottom - row as f32));

        // The same at the top edge.
        let scroll = 50.0 * row as f32 + row as f32 / 2.0 - top;
        let target = outline_follow_scroll(len, 50, 49, viewport, row, blank, scroll, band);
        assert!(close(target, scroll - row as f32));
        assert!(close(focus(49, target), top), "focus stays put");
    }

    #[test]
    fn outline_focus_consumes_the_edge_blank_before_releasing() {
        let row = OUTLINE_ROW_HEIGHT;
        let viewport = 30 * row;
        let len = 100;
        let blank = 100.0;
        let band = OUTLINE_FOCUS_BAND_RATIO;
        let focus =
            |selected: usize, scroll: f32| selected as f32 * row as f32 + row as f32 / 2.0 - scroll;

        // At the top the row stays in the blank while the list slides up.
        let mut scroll = -blank;
        let mut focus_y = focus(0, scroll);
        for selected in 0..3 {
            let target = outline_follow_scroll(
                len,
                selected,
                selected + 1,
                viewport,
                row,
                blank,
                scroll,
                band,
            );
            assert!(
                close(focus(selected + 1, target), focus_y),
                "row stays put while the blank is used up"
            );
            assert!(target > scroll, "the list slides up");
            scroll = target;
            focus_y = focus(selected + 1, scroll);
        }
        // Once the blank is gone the row is released and moves down.
        let target = outline_follow_scroll(len, 3, 4, viewport, row, blank, scroll, band);
        assert!(close(target, 0.0), "the blank is used up at the flush edge");
        assert!(focus(4, target) > focus_y, "the row is released");

        // Reversing at the flush edge restores the blank while the row keeps
        // its screen position, instead of jumping to the band edge.
        let back = outline_follow_scroll(len, 4, 3, viewport, row, blank, target, band);
        assert!(close(back, -(row as f32)), "the blank is restored");
        assert!(
            close(focus(3, back), focus(4, target)),
            "the row stays put while the blank is restored"
        );

        // Mirror image at the bottom: the row stays in the bottom blank
        // while the list slides down, then is released into the band.
        let flush_max = len as f32 * row as f32 - viewport as f32;
        let mut scroll = flush_max + blank;
        let mut focus_y = focus(len - 1, scroll);
        for selected in (len - 4..len - 1).rev() {
            let target = outline_follow_scroll(
                len,
                selected + 1,
                selected,
                viewport,
                row,
                blank,
                scroll,
                band,
            );
            assert!(
                close(focus(selected, target), focus_y),
                "row stays put while the bottom blank is used up"
            );
            assert!(target < scroll, "the list slides down");
            scroll = target;
            focus_y = focus(selected, scroll);
        }
        let target =
            outline_follow_scroll(len, len - 4, len - 5, viewport, row, blank, scroll, band);
        assert!(
            close(target, flush_max),
            "the bottom blank is used up at the flush edge"
        );
        assert!(focus(len - 5, target) < focus_y, "the row is released");

        // Reversing at the bottom flush edge restores the blank the same way.
        let back = outline_follow_scroll(len, len - 5, len - 4, viewport, row, blank, target, band);
        assert!(close(back, flush_max + row as f32), "the blank is restored");
        assert!(
            close(focus(len - 4, back), focus(len - 5, target)),
            "the row stays put while the bottom blank is restored"
        );
    }

    #[test]
    fn outline_long_jumps_land_at_the_far_edge_not_the_near_blank() {
        let row = OUTLINE_ROW_HEIGHT;
        let viewport = 30 * row;
        let len = 100;
        let blank = 100.0;
        let band = OUTLINE_FOCUS_BAND_RATIO;
        let flush_max = len as f32 * row as f32 - viewport as f32;

        // From the top blank, End must reach the bottom blank.
        let end = outline_follow_scroll(len, 0, len - 1, viewport, row, blank, -blank, band);
        assert!(close(end, flush_max + blank), "End reaches the bottom");

        // From the bottom blank, Home must reach the top blank.
        let home = outline_follow_scroll(
            len,
            len - 1,
            0,
            viewport,
            row,
            blank,
            flush_max + blank,
            band,
        );
        assert!(close(home, -blank), "Home reaches the top");
    }

    #[test]
    fn short_outline_stays_centered_while_focus_moves() {
        let row = OUTLINE_ROW_HEIGHT;
        let viewport = 30 * row;
        let len = 5;
        let centered = -(viewport as f32 - len as f32 * row as f32) / 2.0;
        for selected in 1..len {
            assert!(close(
                outline_follow_scroll(
                    len,
                    selected - 1,
                    selected,
                    viewport,
                    row,
                    100.0,
                    centered,
                    OUTLINE_FOCUS_BAND_RATIO,
                ),
                centered
            ));
        }
    }

    #[test]
    fn outline_spring_only_runs_inside_the_cached_window() {
        let row = OUTLINE_ROW_HEIGHT;
        let viewport = 10 * row;
        let len = 100;
        let blank = 100.0;

        // A short list is fully covered by its own window.
        let short = 5;
        assert!(outline_window_covers(
            outline_centered_scroll(short, 0, viewport, row, blank),
            viewport,
            short,
            row,
            0,
            short,
        ));

        // The first row's elastic margin is intentional; its rows are covered
        // by a window that starts at the top.
        assert!(outline_window_covers(
            outline_centered_scroll(len, 0, viewport, row, blank),
            viewport,
            len,
            row,
            0,
            len,
        ));

        // A distant Home jump is not covered by a middle window.
        assert!(!outline_window_covers(
            outline_centered_scroll(len, 0, viewport, row, blank),
            viewport,
            len,
            row,
            40,
            40,
        ));

        // A move inside the cached margin can glide.
        assert!(outline_window_covers(
            outline_centered_scroll(len, 50, viewport, row, blank),
            viewport,
            len,
            row,
            40,
            40,
        ));

        // The last row's elastic margin is intentional too.
        assert!(outline_window_covers(
            outline_centered_scroll(len, len - 1, viewport, row, blank),
            viewport,
            len,
            row,
            len - 40,
            40,
        ));
    }

    fn outline_entries() -> Vec<OutlineEntry> {
        vec![
            OutlineEntry {
                title: "one".to_string(),
                page: Some(1),
                depth: 0,
            },
            OutlineEntry {
                title: "two".to_string(),
                page: Some(100),
                depth: 0,
            },
            OutlineEntry {
                title: "three".to_string(),
                page: Some(200),
                depth: 0,
            },
        ]
    }

    #[test]
    fn outline_entry_is_the_chapter_containing_the_page() {
        let outline = outline_entries();
        assert_eq!(outline_entry_for_page(&outline, 1), Some(0));
        assert_eq!(outline_entry_for_page(&outline, 99), Some(0));
        assert_eq!(outline_entry_for_page(&outline, 100), Some(1));
        assert_eq!(outline_entry_for_page(&outline, 105), Some(1));
        assert_eq!(outline_entry_for_page(&outline, 250), Some(2));
        // Before the first chapter there is no containing entry, so opening
        // selects the first chapter and targets its own page.
        assert_eq!(outline_entry_for_page(&outline, 0), None);
        assert_eq!(outline_selection_for_page(&outline, 0), 0);
        assert_eq!(
            outline_target_page(&outline, 0, None, Some(0), None, None),
            Some(1)
        );
    }

    #[test]
    fn outline_origin_entry_keeps_the_page_inside_the_chapter() {
        let outline = outline_entries();
        let origin = outline_entry_for_page(&outline, 105).unwrap();
        assert_eq!(origin, 1);

        // The origin entry resolves to the exact page where the outline
        // opened, while other entries keep their own destination.
        assert_eq!(
            outline_target_page(&outline, origin, Some(origin), Some(105), None, None),
            Some(105)
        );
        assert_eq!(
            outline_target_page(&outline, 2, Some(origin), Some(105), None, None),
            Some(200)
        );

        // Focusing another chapter and returning must not fall back to the
        // origin chapter's first page.
        let _ = outline_target_page(&outline, 2, Some(origin), Some(105), None, None);
        assert_eq!(
            outline_target_page(&outline, origin, Some(origin), Some(105), None, None),
            Some(105)
        );

        // Without a remembered origin the entry's own page is used.
        assert_eq!(
            outline_target_page(&outline, origin, None, None, None, None),
            Some(100)
        );
        assert_eq!(
            outline_target_page(&outline, 99, Some(origin), Some(105), None, None),
            None
        );
    }

    #[test]
    fn outline_key_is_the_ancestor_index_path() {
        let outline = nested_outline_entries();
        assert_eq!(outline_key(&outline, 0), "0");
        assert_eq!(outline_key(&outline, 1), "0/1");
        assert_eq!(outline_key(&outline, 2), "0/1/2");
        assert_eq!(outline_key(&outline, 4), "0/4");
        assert_eq!(outline_key(&outline, 5), "5");
        assert_eq!(outline_key(&outline, 6), "5/6");
        assert_eq!(outline_key(&outline, 99), "");
    }

    #[test]
    fn outline_section_record_overrides_the_chapter_start() {
        let outline = nested_outline_entries();
        // Section 1.2 starts at page 8 and owns pages 8 through 11.
        assert_eq!(
            outline_target_page(&outline, 3, None, None, Some(10), Some(30)),
            Some(10)
        );
        // A stale page past the section is clamped back into its range.
        assert_eq!(
            outline_target_page(&outline, 3, None, None, Some(25), Some(30)),
            Some(11)
        );
        // Without a record the entry's own destination is used.
        assert_eq!(
            outline_target_page(&outline, 3, None, None, None, Some(30)),
            Some(8)
        );
        // The origin page still wins for the entry the outline opened in.
        assert_eq!(
            outline_target_page(&outline, 3, Some(3), Some(9), Some(10), Some(30)),
            Some(9)
        );
        // A parent keeps the last position reached anywhere in its subtree.
        assert_eq!(
            outline_target_page(&outline, 1, None, None, Some(6), Some(30)),
            Some(6)
        );
    }

    #[test]
    fn outline_target_falls_back_to_the_first_descendant() {
        let outline = vec![
            OutlineEntry {
                title: "part".to_string(),
                page: None,
                depth: 0,
            },
            OutlineEntry {
                title: "chapter".to_string(),
                page: Some(4),
                depth: 1,
            },
        ];
        assert_eq!(
            outline_target_page(&outline, 0, None, None, None, Some(20)),
            Some(4)
        );
        assert_eq!(
            outline_target_page(&outline, 0, None, None, Some(7), Some(20)),
            Some(7)
        );
    }

    fn nested_outline_entries() -> Vec<OutlineEntry> {
        vec![
            OutlineEntry {
                title: "part a".to_string(),
                page: Some(1),
                depth: 0,
            },
            OutlineEntry {
                title: "chapter 1".to_string(),
                page: Some(1),
                depth: 1,
            },
            OutlineEntry {
                title: "section 1.1".to_string(),
                page: Some(3),
                depth: 2,
            },
            OutlineEntry {
                title: "section 1.2".to_string(),
                page: Some(8),
                depth: 2,
            },
            OutlineEntry {
                title: "chapter 2".to_string(),
                page: Some(12),
                depth: 1,
            },
            OutlineEntry {
                title: "part b".to_string(),
                page: Some(20),
                depth: 0,
            },
            OutlineEntry {
                title: "chapter 3".to_string(),
                page: Some(20),
                depth: 1,
            },
        ]
    }

    #[test]
    fn outline_node_edges_follow_the_hierarchy() {
        let outline = nested_outline_entries();
        assert_eq!(outline_parent_index(&outline, 0), None);
        assert_eq!(outline_parent_index(&outline, 1), Some(0));
        assert_eq!(outline_parent_index(&outline, 2), Some(1));
        assert_eq!(outline_parent_index(&outline, 4), Some(0));
        assert_eq!(outline_parent_index(&outline, 6), Some(5));

        let range = |index| {
            let range = outline_node_range(&outline, index, 30).unwrap();
            (range.first, range.last)
        };
        assert_eq!(outline_node_first_page(&outline, 0), Some(1));
        assert_eq!(range(0), (1, 19));
        assert_eq!(range(1), (1, 11));
        assert_eq!(range(2), (3, 7));
        assert_eq!(range(4), (12, 19));
        assert_eq!(range(5), (20, 30));
    }

    #[test]
    fn edge_state_uses_bits_for_occupied_edges() {
        let range = PageRange { first: 3, last: 7 };
        assert_eq!(EdgeState::at(5, 5, range).0, 0);
        assert!(EdgeState::at(3, 3, range).occupied(Edge::FIRST));
        assert!(!EdgeState::at(3, 3, range).occupied(Edge::LAST));
        assert!(EdgeState::at(7, 7, range).occupied(Edge::LAST));
        assert!(!EdgeState::at(7, 7, range).occupied(Edge::FIRST));

        // A one-page node occupies both bits, so either jump climbs instead of
        // stopping on the same page.
        let single = PageRange { first: 5, last: 5 };
        let state = EdgeState::at(5, 5, single);
        assert!(state.occupied(Edge::FIRST));
        assert!(state.occupied(Edge::LAST));
    }

    #[test]
    fn first_page_walks_out_of_nested_nodes() {
        let outline = nested_outline_entries();
        let first =
            |page, visible| outline_edge_target(&outline, page, Some(30), Edge::FIRST, visible);
        assert_eq!(first(5, 1), Some(3));
        // At the node's last page, first-page jumps back into the same node.
        assert_eq!(first(7, 1), Some(3));
        // At the node's first page, first-page climbs to the parent.
        assert_eq!(first(3, 1), Some(1));
        assert_eq!(first(1, 1), None);
        assert_eq!(first(12, 1), Some(1));
        // Part B and chapter 3 share page 20, so both edges are already on
        // screen and the jump continues to the document start.
        assert_eq!(first(20, 1), Some(1));
        assert_eq!(first(2, 2), Some(1));
    }

    #[test]
    fn last_page_walks_out_of_nested_nodes() {
        let outline = nested_outline_entries();
        let last =
            |page, visible| outline_edge_target(&outline, page, Some(30), Edge::LAST, visible);
        assert_eq!(last(5, 1), Some(7));
        // At the node's first page, last-page jumps into the same node.
        assert_eq!(last(3, 1), Some(7));
        // At the node's last page, last-page climbs to the parent.
        assert_eq!(last(7, 1), Some(11));
        assert_eq!(last(11, 1), Some(19));
        assert_eq!(last(19, 1), Some(30));
        assert_eq!(last(30, 1), None);

        // In a spread the node's last page can already be the second visible
        // page, which counts as being at the edge.
        assert_eq!(last(5, 2), Some(6));
        assert_eq!(last(6, 2), Some(10));
        assert_eq!(last(10, 2), Some(18));
        assert_eq!(last(18, 2), Some(29));
        assert_eq!(last(29, 2), None);
    }

    #[test]
    fn outline_nodes_without_pages_use_the_next_destination() {
        let outline = vec![
            OutlineEntry {
                title: "part".to_string(),
                page: None,
                depth: 0,
            },
            OutlineEntry {
                title: "chapter".to_string(),
                page: Some(4),
                depth: 1,
            },
            OutlineEntry {
                title: "next part".to_string(),
                page: None,
                depth: 0,
            },
            OutlineEntry {
                title: "next chapter".to_string(),
                page: Some(10),
                depth: 1,
            },
        ];
        assert_eq!(outline_node_first_page(&outline, 0), Some(4));
        let range = outline_node_range(&outline, 0, 20).unwrap();
        assert_eq!((range.first, range.last), (4, 9));
        assert_eq!(outline_node_first_page(&outline, 2), Some(10));
    }

    #[test]
    fn outline_preview_skips_oversized_zoomed_pages() {
        let small = PageBitmap {
            width: 1000,
            height: 1000,
            pixels: Vec::new(),
        };
        let large = PageBitmap {
            width: 3000,
            height: 2000,
            pixels: Vec::new(),
        };
        assert!(outline_preview_allowed(Fit::Page, Some(&large)));
        assert!(outline_preview_allowed(Fit::None, Some(&small)));
        assert!(!outline_preview_allowed(Fit::None, Some(&large)));
        assert!(!outline_preview_allowed(Fit::None, None));
    }

    #[test]
    fn zoom_center_roundtrips_with_scaled_bitmaps() {
        let viewport = (1100, 900);
        let old_page = (634, 1200);
        let new_page = (793, 1500);
        let scroll = (0.0, 100.0);

        let point = page_point_at_viewport_center(viewport, 0, old_page, scroll);
        let zoomed_scroll = scroll_for_page_point(viewport, 0, new_page, point);
        let zoomed_point = page_point_at_viewport_center(viewport, 0, new_page, zoomed_scroll);
        assert!(close(point.0, zoomed_point.0));
        assert!(close(point.1, zoomed_point.1));

        let restored_scroll = scroll_for_page_point(viewport, 0, old_page, zoomed_point);
        assert!(close(scroll.0, restored_scroll.0));
        assert!(close(scroll.1, restored_scroll.1));
    }

    #[test]
    fn cursor_anchored_zoom_roundtrips() {
        let viewport = (1100, 900);
        let old_page = (634, 1200);
        let new_page = (793, 1500);
        let scroll = (20.0, 80.0);
        let cursor = (280.0, 210.0);

        let point = page_point_at_screen(viewport, 0, old_page, scroll, cursor);
        let zoomed_scroll = scroll_for_page_point_at_screen(viewport, 0, new_page, point, cursor);
        let zoomed_point = page_point_at_screen(viewport, 0, new_page, zoomed_scroll, cursor);
        assert!(close(point.0, zoomed_point.0));
        assert!(close(point.1, zoomed_point.1));

        let restored = scroll_for_page_point_at_screen(viewport, 0, old_page, zoomed_point, cursor);
        assert!(close(scroll.0, restored.0));
        assert!(close(scroll.1, restored.1));
    }

    #[test]
    fn zoom_out_centers_a_short_page_and_roundtrips() {
        let viewport = (1100, 900);
        let fit_page = (634, 900);
        let short_page = (508, 720);

        let point = page_point_at_viewport_center(viewport, 0, fit_page, (0.0, 0.0));
        let short_scroll = scroll_for_page_point(viewport, 0, short_page, point);
        assert!(close(short_scroll.0, 0.0));
        assert!(close(short_scroll.1, -90.0));

        let short_point = page_point_at_viewport_center(viewport, 0, short_page, short_scroll);
        let restored = scroll_for_page_point(viewport, 0, fit_page, short_point);
        assert!(close(restored.0, 0.0));
        assert!(close(restored.1, 0.0));
    }

    #[test]
    fn resize_preview_finishes_without_a_render_at_explicit_zoom() {
        assert!(resize_preview_done(Fit::None, false));
        assert!(resize_preview_done(Fit::Page, true));
        assert!(!resize_preview_done(Fit::Page, false));
    }

    #[test]
    fn window_index_handles_non_contiguous_reflow_pages() {
        assert_eq!(window_index_for(&[1, 2, 3, 4], 3), 2);
        assert_eq!(window_index_for(&[1, 3, 4, 6], 3), 1);
        assert_eq!(window_index_for(&[2, 4], 2), 0);
        assert_eq!(window_index_for(&[], 7), 0);
    }

    #[test]
    fn spread_width_adds_the_gutter_only_with_a_second_page() {
        let widths = [100, 120, 80];
        assert_eq!(spread_width_for_index(&widths, 4, 0, false, 2), 224);
        assert_eq!(spread_width_for_index(&widths, 4, 1, false, 2), 204);
        assert_eq!(spread_width_for_index(&widths, 4, 2, false, 1), 80);
        assert_eq!(spread_width_for_index(&widths, 4, 3, false, 0), 0);
    }

    #[test]
    fn right_to_left_spreads_mirror_slots_and_offsets() {
        let widths = [100, 120, 80];
        // Visual slots are pages 3, 2, 1.
        assert_eq!(page_index_for_slot(3, 0, true), Some(2));
        assert_eq!(page_index_for_slot(3, 1, true), Some(1));
        assert_eq!(page_index_for_slot(3, 2, true), Some(0));
        assert_eq!(page_index_for_slot(3, 3, true), None);
        // The visible spread starts at its left page, not at the current page.
        assert_eq!(spread_left_slot(3, 0, true), 1);
        assert_eq!(spread_left_slot(3, 1, true), 0);
        assert_eq!(spread_left_slot(3, 2, true), 0);
        assert_eq!(spread_left_slot(6, 0, true), 4);
        assert_eq!(spread_left_slot(6, 2, true), 2);
        assert_eq!(spread_left_slot(6, 4, true), 0);
        assert_eq!(spread_left_slot(6, 5, true), 0);
        assert_eq!(spread_left_slot(6, 2, false), 2);
        // Slot 0 is page 3 (80), slot 1 is page 2 (120 + 4 gutter).
        assert_eq!(spread_width_for_index(&widths, 4, 0, true, 2), 204);
        assert_eq!(spread_width_for_index(&widths, 4, 1, true, 2), 224);
        assert_eq!(spread_width_for_index(&widths, 4, 2, true, 1), 100);
        assert_eq!(spread_width_for_index(&widths, 4, 3, true, 0), 0);
        // Offsets grow from the left edge of the reversed strip.
        assert_eq!(spread_offset_for(&widths, 4, 0, true), 0.0);
        assert_eq!(spread_offset_for(&widths, 4, 1, true), 84.0);
        assert_eq!(spread_offset_for(&widths, 4, 2, true), 208.0);
        // The left-to-right layout keeps the original order.
        assert_eq!(spread_offset_for(&widths, 4, 1, false), 104.0);
        assert_eq!(spread_offset_for(&widths, 4, 2, false), 228.0);
    }

    #[test]
    fn visible_window_anchor_ignores_strip_offset() {
        // The page bitmap for a spread is wider than the visible window. The
        // anchor must be relative to the window edge, not the strip origin.
        let viewport = (1100, 900);
        let visible_window = (1100, 900);
        let scroll = (100.0, 0.0);
        let point = page_point_at_screen(viewport, 0, visible_window, scroll, (450.0, 450.0));
        assert!(close(point.0, 0.5));
        assert!(close(point.1, 0.5));
        let restored =
            scroll_for_page_point_at_screen(viewport, 0, visible_window, point, (450.0, 450.0));
        assert!(close(restored.0, scroll.0));
        assert!(close(restored.1, 0.0));
    }
}
