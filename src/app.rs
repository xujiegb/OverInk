#![forbid(unsafe_code)]

mod canvas;
mod ink;

use canvas::DirtyReason;
mod osk;
mod panel;
#[cfg(test)]
mod pen_input_tests;
mod screenshot;
mod stylus;
mod text;

use crate::sdl::dialog::{DialogKind, FileDialog};
use crate::{
    appearance::{KeyboardSource, Language, Preferences, Status, Text, ThemeMonitor, text},
    color::{InkColor, PRESETS},
    display::{Display, Pages},
    export,
    fonts::TextFonts,
    frame_rate::{FramePacer, FrameRate},
    gui,
    icc::ColorManager,
    model::{Bounds, EraseError, Erasure, History, MAX_POINTS, Point, Stroke, Tool},
    sdl::*,
    touch::{self, TouchKey},
};
use screenshot::{Destination, MenuAction, SaveError, Screenshot};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
struct PendingPenDown {
    timestamp: u64,
    point: Option<Point>,
    eraser: bool,
}

#[derive(Default, Clone, Copy)]
struct Pen {
    pressure: f32,
    tilt: [f32; 2],
    has_pressure: bool,
    down: bool,
    pending_down: Option<PendingPenDown>,
}
impl Pen {
    fn point(self, x: f32, y: f32) -> Option<Point> {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        let pressure = if self.has_pressure {
            self.pressure
        } else {
            0.5
        };
        Some(Point::new(x, y, pressure, self.tilt))
    }
    fn finish(&mut self) {
        self.pressure = 0.;
        self.has_pressure = false;
        self.down = false;
        self.pending_down = None;
    }
}

#[derive(Clone, Copy)]
enum PenEvent {
    Proximity(SDL_PenProximityEvent),
    Tip(SDL_PenTouchEvent),
    Motion(SDL_PenMotionEvent),
    Axis(SDL_PenAxisEvent),
}

impl PenEvent {
    fn read(event: &SDL_Event, ty: SDL_EventType) -> Option<Self> {
        match ty {
            SDL_EVENT_PEN_PROXIMITY_IN | SDL_EVENT_PEN_PROXIMITY_OUT => {
                pen_proximity_event(event).map(Self::Proximity)
            }
            SDL_EVENT_PEN_DOWN | SDL_EVENT_PEN_UP => pen_touch_event(event).map(Self::Tip),
            SDL_EVENT_PEN_MOTION => pen_motion_event(event).map(Self::Motion),
            SDL_EVENT_PEN_AXIS => pen_axis_event(event).map(Self::Axis),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PenPresence {
    Contact,
    Proximity,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Mouse(u8),
    Pen(u32),
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gesture {
    Ink,
    Erase(u64),
    Laser(u64),
}
#[derive(Clone, Copy)]
struct Contact {
    source: Source,
    gesture: Gesture,
    last: Point,
    // Whether the stroke has received real pressure for its initial points.
    measured_pressure: bool,
}
struct FingerStroke {
    gesture: Gesture,
    stroke: Option<Stroke>,
    fragments: Vec<Stroke>,
    last: Option<Point>,
}
struct LaserSample {
    point: Point,
    at: Instant,
    starts_segment: bool,
}
const LEFT_BUTTON: u8 = SDL_BUTTON_LEFT as u8;
const RIGHT_BUTTON: u8 = SDL_BUTTON_RIGHT as u8;
const LASER_LIFETIME: Duration = Duration::from_millis(900);
const MAX_LASER_SAMPLES: usize = 4096;
const X11_DISPLAY_POLL: Duration = Duration::from_millis(500);
const IDLE_EVENT_WAIT: Duration = Duration::from_secs(30);
const AUTOSAVE_INTERVAL: Duration = Duration::from_secs(10);
#[derive(Default)]
struct Commands {
    mode: bool,
    display: Option<u32>,
    quit: bool,
    pick: bool,
    frame_rate: bool,
    background: bool,
    preferences: bool,
    #[cfg(target_os = "linux")]
    gnome_action: Option<crate::gnome::Action>,
    redraw_canvas: bool,
    font_selection: Option<usize>,
    reset_font: bool,
    font_reorder: Option<(usize, usize)>,
    font_remove: Option<String>,
    screenshot: bool,
    screenshot_folder: bool,
    reset_screenshot_folder: bool,
}

enum HistoryAction {
    Undo,
    Redo,
    Clear,
}

struct CanvasInput {
    protected: Option<crate::controller::Rect>,
    pens: BTreeMap<u32, Pen>,
    pen_proximity: BTreeMap<u32, PenPresence>,
    touches: BTreeMap<TouchKey, FingerStroke>,
    contact: Option<Contact>,
    laser: BTreeMap<u64, VecDeque<LaserSample>>,
    next_gesture: u64,
    pending_erasures: BTreeMap<u64, Erasure>,
    ink_damage: Option<Bounds>,
    canvas_units: f32,
    text: text::TextInput,
}

impl Default for CanvasInput {
    fn default() -> Self {
        Self {
            protected: None,
            pens: BTreeMap::new(),
            pen_proximity: BTreeMap::new(),
            touches: BTreeMap::new(),
            contact: None,
            laser: BTreeMap::new(),
            next_gesture: 0,
            pending_erasures: BTreeMap::new(),
            ink_damage: None,
            canvas_units: 1.,
            text: text::TextInput::default(),
        }
    }
}

impl CanvasInput {
    fn has_contacts(&self) -> bool {
        self.contact.is_some() || !self.touches.is_empty()
    }

    fn prune_laser(&mut self, now: Instant) {
        self.laser.retain(|_, trail| {
            while trail
                .front()
                .is_some_and(|sample| now.duration_since(sample.at) >= LASER_LIFETIME)
            {
                trail.pop_front();
            }
            !trail.is_empty()
        });
    }

    fn cancel_erasure(&mut self, id: u64) {
        if let Some(draft) = self.pending_erasures.remove(&id)
            && let Some(bounds) = draft.affected(!self.pending_erasures.is_empty())
        {
            Bounds::include(&mut self.ink_damage, bounds);
        }
    }

    fn eraser_budget(&self, id: u64) -> usize {
        Erasure::available_budget(
            self.pending_erasures
                .iter()
                .filter(|(other, _)| **other != id)
                .map(|(_, draft)| draft),
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Board {
    White,
    Black,
}

struct App {
    input: CanvasInput,
    pen_double: stylus::PenDoubleTap,
    pen_hover_reliable: bool,
    parked_input: BTreeMap<u32, CanvasInput>,
    multi: bool,
    history: History,
    tool: Tool,
    color: InkColor,
    hex_entry: crate::color::HexEntry,
    picking: bool,
    width: f32,
    opacity: f32,
    pressure: bool,
    curve: f32,
    pass: bool,
    wait_for_mouse_up: bool,
    hidden: bool,
    board: Option<Board>,
    display: usize,
    displays: Vec<Display>,
    pages: Pages,
    frame_rate: FrameRate,
    preferences: Preferences,
    text_fonts: TextFonts,
    font_catalog: Option<Vec<crate::fonts::SystemFont>>,
    font_search: String,
    adding_font: bool,
    screenshot: Screenshot,
    #[cfg(target_os = "linux")]
    gnome_guide: Option<crate::gnome::Guide>,
    language: Language,
    suspended: bool,
    frozen: bool,
    panel: Option<crate::toolbar::Panel>,
    panel_retiring: Option<crate::toolbar::Panel>,
    touch_enabled: bool,
    status: Status,
    path: String,
    save_path: PathBuf,
    last_save: Instant,
}
impl App {
    fn mouse_mode_status() -> Status {
        text("Mouse mode. Click the desktop or select a drawing tool to resume.").into()
    }

    fn new(
        board: bool,
        display: usize,
        displays: Vec<Display>,
        base: &Path,
        preferences: Preferences,
    ) -> Self {
        let save_path = base.join("session.overink.json");
        let mut history = History::default();
        let display = display.min(displays.len().saturating_sub(1));
        let suspended = displays.is_empty();
        let mut pages = Pages::new(displays.get(display).map(|d| d.id));
        pages.sync(&mut history, &displays);
        let mut status = Self::mouse_mode_status();
        if preferences.restores_session() && save_path.exists() {
            match pages.load(&mut history, &save_path, true) {
                Ok(0) => {}
                Ok(pending) => status = pending_pages(pending),
                Err(error) => status = text("Session restore failed").detail(error),
            }
        }
        Self {
            input: CanvasInput::default(),
            pen_double: stylus::PenDoubleTap::default(),
            pen_hover_reliable: true,
            parked_input: BTreeMap::new(),
            multi: false,
            history,
            // Mouse mode is active on launch; remember Pen for Space to resume.
            tool: Tool::Pen,
            color: InkColor::default(),
            hex_entry: crate::color::HexEntry::new(InkColor::default()),
            picking: false,
            width: 5.,
            opacity: 1.,
            pressure: true,
            curve: 1.,
            pass: true,
            // No button was pressed to enter mouse mode during startup.
            wait_for_mouse_up: false,
            hidden: false,
            board: board.then_some(Board::White),
            display,
            displays,
            pages,
            frame_rate: FrameRate::load(&base.join("frame-rate.json")),
            language: preferences.language.unwrap_or_else(Language::system),
            preferences,
            text_fonts: TextFonts::load(&base.join("annotation-font")),
            font_catalog: None,
            font_search: String::new(),
            adding_font: false,
            screenshot: Screenshot::default(),
            #[cfg(target_os = "linux")]
            gnome_guide: None,
            suspended,
            frozen: false,
            panel: None,
            panel_retiring: None,
            touch_enabled: true,
            status,
            path: base
                .join("drawing.overink.json")
                .to_string_lossy()
                .into_owned(),
            save_path,
            last_save: Instant::now(),
        }
    }
    fn stroke(&self, tool: Tool) -> Stroke {
        Stroke {
            tool,
            color: self.color,
            width: if tool == Tool::Marker {
                self.width * 3. * self.input.canvas_units
            } else {
                self.width * self.input.canvas_units
            },
            opacity: if tool == Tool::Marker {
                self.opacity * 0.32
            } else if tool == Tool::Pencil {
                self.opacity * 0.68
            } else {
                self.opacity
            },
            pressure_curve: self.curve,
            pressure_enabled: self.pressure
                && matches!(tool, Tool::Pen | Tool::Pencil | Tool::Marker),
            points: vec![],
        }
    }
    fn gesture(&mut self, tool: Tool) -> Gesture {
        match tool {
            Tool::Eraser | Tool::Laser => {
                self.input.next_gesture += 1;
                if tool == Tool::Eraser {
                    Gesture::Erase(self.input.next_gesture)
                } else {
                    Gesture::Laser(self.input.next_gesture)
                }
            }
            _ => Gesture::Ink,
        }
    }
    fn erase_sample(&mut self, id: u64, point: Point) {
        let radius = self.width.max(12.) * self.input.canvas_units;
        let point_count = self.draft_point_count();
        let budget = self.input.eraser_budget(id);
        let draft = self.input.pending_erasures.entry(id).or_default();
        draft.sample(&self.history, point_count, budget, point, radius);
        if let Some(bounds) = draft.take_damage() {
            Bounds::include(&mut self.input.ink_damage, bounds);
        }
    }
    fn commit_erase(&mut self, id: u64) {
        let Some(erase) = self.input.pending_erasures.remove(&id) else {
            return;
        };
        let points = self.draft_point_count();
        if let Err(error) = erase.commit(
            &mut self.history,
            &mut self.input.pending_erasures,
            points,
            &mut self.input.ink_damage,
        ) {
            self.show_sample_limit(match error {
                EraseError::Samples => {
                    text("This erase would exceed the one million sample limit.")
                }
                EraseError::Preview => {
                    text("This erase reached the preview limit. Erase in shorter passes.")
                }
            });
        }
    }
    fn show_sample_limit(&mut self, message: Text) {
        self.status = message.into();
        self.panel.get_or_insert(crate::toolbar::Panel::Settings);
    }
    fn can_start_ink(&mut self) -> bool {
        if self.draft_point_count() < MAX_POINTS {
            return true;
        }
        self.show_sample_limit(text(
            "One million sample limit reached. Export and clear the canvas.",
        ));
        false
    }
    fn cancel_gesture(&mut self, gesture: Gesture) {
        match gesture {
            Gesture::Erase(id) => {
                self.input.cancel_erasure(id);
            }
            Gesture::Laser(id) => {
                self.input.laser.remove(&id);
            }
            Gesture::Ink => {}
        }
    }
    fn laser_sample(&mut self, id: u64, point: Point, starts_segment: bool) {
        let trail = self.input.laser.entry(id).or_default();
        let now = Instant::now();
        if !starts_segment
            && let Some(last) = trail.back_mut()
            && last
                .point
                .distance_within(point, Point::MERGE_DISTANCE)
                .is_some()
        {
            last.at = now;
            return;
        }
        if trail.len() >= MAX_LASER_SAMPLES {
            trail.pop_front();
        }
        trail.push_back(LaserSample {
            point,
            at: now,
            starts_segment,
        });
    }
    fn begin(&mut self, source: Source, p: Point, eraser: bool) {
        if self.pass
            || self.hidden
            || self.suspended
            || self.tool.is_text()
            || self.input.protected.is_some_and(|r| r.contains(p.x, p.y))
        {
            return;
        }
        self.finish_contact();
        let tool = if eraser { Tool::Eraser } else { self.tool };
        let gesture = self.gesture(tool);
        match gesture {
            Gesture::Erase(id) => self.erase_sample(id, p),
            Gesture::Laser(id) => self.laser_sample(id, p, true),
            Gesture::Ink => {
                if !self.can_start_ink() {
                    return;
                }
                let mut stroke = self.stroke(tool);
                stroke.points.push(p);
                self.history.active = Some(stroke);
            }
        }
        self.input.contact = Some(Contact {
            source,
            gesture,
            last: p,
            measured_pressure: false,
        });
    }
    fn motion(&mut self, source: Source, p: Point) {
        let Some(contact) = self
            .input
            .contact
            .filter(|contact| contact.source == source)
        else {
            return;
        };
        if self
            .input
            .protected
            .is_some_and(|r| r.contains(p.x, p.y) || r.crosses(contact.last, p))
        {
            self.finish_contact();
            return;
        }
        if self.pass || self.hidden || self.suspended {
            return;
        }
        self.input.contact = Some(Contact { last: p, ..contact });
        match contact.gesture {
            Gesture::Erase(id) => self.erase_sample(id, p),
            Gesture::Laser(id) => self.laser_sample(id, p, false),
            Gesture::Ink => {
                let can_append = self.draft_point_count() < MAX_POINTS;
                if let Some(stroke) = &mut self.history.active {
                    Self::append(stroke, p, can_append);
                }
            }
        }
    }
    /// SDL's Cocoa backend sends PEN_DOWN before PEN_MOTION for the same
    /// NSEvent, and the DOWN event carries the *previous* pen coordinates.
    /// Start from the following same-timestamp motion/axis instead. On other
    /// platforms the DOWN coordinates are authoritative.
    fn begin_pen(&mut self, id: u32, p: Point, eraser: bool, has_pressure: bool) {
        let source = Source::Pen(id);
        self.begin(source, p, eraser);
        let accepted = self
            .input
            .contact
            .is_some_and(|contact| contact.source == source);
        self.input.pens.entry(id).or_default().down = accepted;
        if let Some(contact) = &mut self.input.contact
            && contact.source == source
        {
            contact.measured_pressure = has_pressure;
        }
    }

    fn pen_motion(&mut self, source: Source, p: Point, has_pressure: bool) {
        if has_pressure
            && let Some(contact) = &mut self.input.contact
            && contact.source == source
            && !contact.measured_pressure
            && let Some(stroke) = &mut self.history.active
            && stroke.pressure_enabled
        {
            for point in &mut stroke.points {
                point.pressure = p.pressure;
            }
            contact.measured_pressure = true;
        }
        self.motion(source, p);
    }
    fn append(stroke: &mut Stroke, p: Point, can_append: bool) {
        if stroke.tool.is_shape() {
            if stroke.points.len() == 1 && can_append {
                stroke.points.push(p);
            } else if let Some(end) = stroke.points.get_mut(1) {
                *end = p;
            }
            return;
        }
        if let Some(last) = stroke.points.last_mut()
            && let Some(distance) = last.distance_within(p, 0.15)
        {
            let pressure_enabled = stroke.pressure_enabled;
            let pencil = stroke.tool == Tool::Pencil;
            if distance <= Point::MERGE_DISTANCE {
                last.merge_sample(p, pressure_enabled, pencil);
                return;
            }
            let new_pressure = pressure_enabled && (last.pressure - p.pressure).abs() > 0.00001;
            let new_tilt = pencil && last.tilt != p.tilt;
            if !new_pressure && !new_tilt {
                return;
            }
        }
        if can_append && stroke.points.len() < 100_000 {
            stroke.points.push(p);
        }
    }
    fn end(&mut self, source: Source) {
        if self
            .input
            .contact
            .is_some_and(|contact| contact.source == source)
        {
            self.finish_contact();
        }
    }
    fn finish_contact(&mut self) {
        if let Some(contact) = self.input.contact.take() {
            if let Gesture::Erase(id) = contact.gesture {
                self.commit_erase(id);
            }
            if let Source::Pen(id) = contact.source
                && let Some(pen) = self.input.pens.get_mut(&id)
            {
                pen.down = false;
            }
        }
        self.history.commit();
    }
    fn discard_touches(&mut self) {
        for finger in std::mem::take(&mut self.input.touches).into_values() {
            self.cancel_gesture(finger.gesture);
        }
    }
    fn stop(&mut self) {
        self.input.text.finish(&mut self.history);
        self.input.text.cancel_press();
        self.finish_contact();
        self.commit_touches();
        self.reset_pens();
    }
    fn reset_pens(&mut self) {
        for pen in self.input.pens.values_mut() {
            pen.finish();
        }
    }
    fn use_mouse(&mut self) {
        self.pass = true;
        self.wait_for_mouse_up = true;
        self.panel = None;
        self.status = Self::mouse_mode_status();
        self.finish_all_contacts();
    }
    fn use_tool(&mut self, tool: Tool) {
        self.finish_all_contacts();
        self.tool = tool;
        self.pass = false;
        self.wait_for_mouse_up = false;
        self.hidden = false;
        if let Some(hint) = match tool {
            Tool::Text => Some(text("Click to add or edit text. Ctrl/Cmd+Enter finishes.")),
            Tool::Select => Some(text(
                "Drag to move. Double-click to edit. Delete removes the box.",
            )),
            _ => None,
        } {
            self.status = hint.into();
        }
    }
    fn switch_pen_eraser(&mut self) -> bool {
        if self.pass || self.picking || self.screenshot.active() {
            return false;
        }
        let next = match self.tool {
            Tool::Pen => Tool::Eraser,
            Tool::Eraser => Tool::Pen,
            _ => Tool::Pen,
        };
        self.use_tool(next);
        self.panel = None;
        true
    }

    fn toggle_mouse(&mut self) {
        if self.pass {
            self.use_tool(self.tool);
        } else {
            self.use_mouse();
        }
    }
    fn mouse_ready(&mut self) -> bool {
        if self.wait_for_mouse_up && mouse_released() {
            self.wait_for_mouse_up = false;
        }
        self.pass && !self.wait_for_mouse_up
    }
    fn reset_contacts(&mut self) {
        self.input.text = text::TextInput::default();
        self.history.active = None;
        self.input.contact = None;
        self.input.touches.clear();
        for draft in self.input.pending_erasures.values() {
            if let Some(bounds) = draft.affected(self.input.pending_erasures.len() > 1) {
                Bounds::include(&mut self.input.ink_damage, bounds);
            }
        }
        self.input.pending_erasures.clear();
        self.reset_pens();
        self.input.laser.clear();
    }
    fn change_history(&mut self, action: HistoryAction) {
        let draft = match action {
            HistoryAction::Undo => {
                self.input.text.finish(&mut self.history);
                None
            }
            HistoryAction::Redo => None,
            HistoryAction::Clear => self.input.text.take_draft(&self.history),
        };
        self.reset_contacts();
        match action {
            HistoryAction::Undo => self.history.undo(),
            HistoryAction::Redo => self.history.redo(),
            HistoryAction::Clear => self.history.clear_with_text(draft),
        }
    }
    fn swap_page(&mut self, id: u32) {
        let previous = self.pages.active;
        if !self.pages.switch(&mut self.history, id) {
            return;
        }
        let next = self.parked_input.remove(&id).unwrap_or_default();
        let previous_input = std::mem::replace(&mut self.input, next);
        if let Some(previous) = previous {
            self.parked_input.insert(previous, previous_input);
        }
        self.display = self.displays.iter().position(|d| d.id == id).unwrap_or(0);
    }
    fn select_page(&mut self, id: u32) {
        if self.pages.active != Some(id) {
            if self.multi {
                self.input.text.deselect(&mut self.history);
                self.swap_page(id);
            } else {
                self.stop();
                self.reset_contacts();
                self.pages.switch(&mut self.history, id);
                self.display = self.displays.iter().position(|d| d.id == id).unwrap_or(0);
            }
        }
    }
    fn on_page<T>(&mut self, id: Option<u32>, f: impl FnOnce(&mut Self) -> T) -> T {
        let previous = self.pages.active;
        if let (Some(previous), Some(id)) = (previous, id)
            && previous != id
        {
            self.swap_page(id);
            let result = f(self);
            self.swap_page(previous);
            result
        } else {
            f(self)
        }
    }
    fn for_each_page(&mut self, mut f: impl FnMut(&mut Self)) {
        f(self);
        // Traversing ordered page IDs avoids allocating a temporary Vec on
        // every Sidecar pen event. on_page restores the key set on return.
        let mut next = self.parked_input.keys().next().copied();
        while let Some(id) = next {
            self.on_page(Some(id), &mut f);
            next = self
                .parked_input
                .range((std::ops::Bound::Excluded(id), std::ops::Bound::Unbounded))
                .next()
                .map(|(id, _)| *id);
        }
    }
    fn finish_all_contacts(&mut self) {
        self.for_each_page(|app| {
            app.stop();
            app.reset_contacts();
        });
    }
    fn has_contacts(&self) -> bool {
        self.input.has_contacts() || self.parked_input.values().any(CanvasInput::has_contacts)
    }
    fn touch_page(&self, key: TouchKey) -> Option<u32> {
        if self.input.touches.contains_key(&key) {
            self.pages.active
        } else {
            self.parked_input
                .iter()
                .find_map(|(id, input)| input.touches.contains_key(&key).then_some(*id))
        }
    }
    fn refresh_displays(&mut self, displays: Vec<Display>, preferred: Option<u32>) -> (bool, bool) {
        let old_layout = self
            .displays
            .iter()
            .find(|d| Some(d.id) == self.pages.active)
            .map(|d| (d.id, d.bounds, d.scale));
        let removed = self
            .displays
            .iter()
            .any(|old| !displays.iter().any(|d| d.id == old.id));
        if self.pages.sync(&mut self.history, &displays) {
            self.input = CanvasInput::default();
        }
        self.parked_input
            .retain(|id, _| displays.iter().any(|d| d.id == *id));
        let target = preferred
            .filter(|id| displays.iter().any(|d| d.id == *id))
            .or(self.pages.active)
            .or_else(|| displays.first().map(|d| d.id));
        self.displays = displays;
        if let Some(id) = target {
            self.select_page(id);
        } else {
            self.reset_contacts();
        }
        self.suspended = target.is_none();
        self.display = self
            .displays
            .iter()
            .position(|d| Some(d.id) == target)
            .unwrap_or(0);
        let new = self.displays.get(self.display);
        let layout = old_layout != new.map(|d| (d.id, d.bounds, d.scale));
        if removed {
            self.status =
                text("Display disconnected. Its ink and undo history were cleared.").into();
        }
        (layout, removed)
    }
    fn refresh_hz(&self) -> f64 {
        self.displays.get(self.display).map_or(0.0, |d| d.refresh)
    }
    fn draft_point_count(&self) -> usize {
        self.history.point_count()
            + self.history.active.as_ref().map_or(0, |s| s.points.len())
            + self
                .input
                .touches
                .values()
                .flat_map(|f| f.fragments.iter().chain(f.stroke.iter()))
                .map(|s| s.points.len())
                .sum::<usize>()
    }
    fn history_buttons(&self) -> [bool; 3] {
        [
            self.history.can_undo() || self.input.text.has_edit(&self.history),
            self.history.can_redo(),
            !self.history.document().is_empty()
                || self.input.text.editing()
                || self.history.active.is_some()
                || self
                    .input
                    .touches
                    .values()
                    .any(|finger| finger.stroke.is_some()),
        ]
    }
    #[cfg(any(target_os = "macos", test))]
    fn has_wide_ink(&self) -> bool {
        self.history.has_wide_gamut_ink()
            || self
                .history
                .active
                .iter()
                .chain(
                    self.input
                        .touches
                        .values()
                        .flat_map(|finger| finger.fragments.iter().chain(finger.stroke.iter())),
                )
                .any(Stroke::has_wide_gamut_ink)
    }
    fn commit_touch(&mut self, finger: FingerStroke) {
        if let Gesture::Erase(id) = finger.gesture {
            self.commit_erase(id);
        }
        let strokes = finger.fragments.into_iter().chain(
            finger
                .stroke
                .into_iter()
                .filter(|stroke| !stroke.points.is_empty()),
        );
        self.history.append(strokes);
    }
    fn commit_touches(&mut self) {
        while let Some((_, finger)) = self.input.touches.pop_first() {
            self.commit_touch(finger);
        }
    }
    fn finish_touch(&mut self, key: TouchKey) {
        if let Some(finger) = self.input.touches.remove(&key) {
            self.commit_touch(finger);
        }
    }
    fn touch_motion(&mut self, key: TouchKey, point: Point) {
        let point_count = self.draft_point_count();
        let can_append = point_count < MAX_POINTS;
        let Some(finger) = self.input.touches.get_mut(&key) else {
            return;
        };
        let inside = self
            .input
            .protected
            .is_some_and(|r| r.contains(point.x, point.y));
        if let Some(stroke) = &mut finger.stroke
            && stroke.tool.is_shape()
        {
            // A shape keeps its original anchor while the finger crosses the
            // toolbar. Rendering clips the part under the toolbar separately.
            if !inside {
                Self::append(stroke, point, can_append);
            }
            return;
        }
        let crosses = self
            .input
            .protected
            .is_some_and(|r| finger.last.is_some_and(|last| r.crosses(last, point)));
        if inside || crosses {
            if let Gesture::Erase(id) = finger.gesture {
                let budget = Erasure::available_budget(
                    self.input
                        .pending_erasures
                        .iter()
                        .filter(|(other, _)| **other != id)
                        .map(|(_, draft)| draft),
                );
                if let Some(erase) = self.input.pending_erasures.get_mut(&id) {
                    erase.break_path(&self.history, point_count, budget);
                    if let Some(bounds) = erase.take_damage() {
                        Bounds::include(&mut self.input.ink_damage, bounds);
                    }
                }
            }
            if let Some(stroke) = &mut finger.stroke
                && !stroke.points.is_empty()
            {
                let points = std::mem::take(&mut stroke.points);
                finger.fragments.push(Stroke {
                    tool: stroke.tool,
                    color: stroke.color,
                    width: stroke.width,
                    opacity: stroke.opacity,
                    pressure_curve: stroke.pressure_curve,
                    pressure_enabled: stroke.pressure_enabled,
                    points,
                });
            }
            finger.last = None;
        }
        if inside {
            return;
        }
        let starts_segment = finger.last.replace(point).is_none();
        match finger.gesture {
            Gesture::Erase(id) => self.erase_sample(id, point),
            Gesture::Laser(id) => self.laser_sample(id, point, starts_segment),
            Gesture::Ink => {
                if let Some(stroke) = &mut finger.stroke {
                    if stroke.points.is_empty() && can_append {
                        stroke.points.push(point);
                    } else {
                        Self::append(stroke, point, can_append);
                    }
                }
            }
        }
    }
    fn touch_event(&mut self, event: SDL_TouchFingerEvent, size: [f32; 2]) {
        let key = TouchKey::from(event);
        if event.r#type == SDL_EVENT_FINGER_CANCELED {
            if let Some(finger) = self.input.touches.remove(&key) {
                self.cancel_gesture(finger.gesture);
            }
            return;
        }
        if event.r#type == SDL_EVENT_FINGER_UP {
            if let Some(point) = touch::point(event, size) {
                self.touch_motion(key, point);
            }
            self.finish_touch(key);
            return;
        }
        if !self.touch_enabled
            || self.pass
            || self.hidden
            || self.suspended
            || self.tool.is_text()
            || !self.input.pen_proximity.is_empty()
        {
            return;
        }
        let Some(point) = touch::point(event, size) else {
            return;
        };
        if event.r#type == SDL_EVENT_FINGER_DOWN {
            // Some touch/Sidecar backends reuse the same touch/finger IDs
            // without delivering the previous UP. A new DOWN is an explicit
            // stroke boundary: commit the stale stroke, never append to it.
            self.finish_touch(key);
            if self
                .input
                .protected
                .is_some_and(|r| r.contains(point.x, point.y))
            {
                return;
            }
            if self.input.touches.len() >= 16 || !touch::starts_on_window(event) {
                return;
            }
            let gesture = self.gesture(self.tool);
            let stroke = if gesture == Gesture::Ink {
                if !self.can_start_ink() {
                    return;
                }
                let mut stroke = self.stroke(self.tool);
                // Capacitive contact pressure is often absent or contact area, not pen force.
                stroke.pressure_enabled = false;
                stroke.points.push(point);
                Some(stroke)
            } else {
                None
            };
            self.input.touches.insert(
                key,
                FingerStroke {
                    gesture,
                    stroke,
                    fragments: Vec::new(),
                    last: None,
                },
            );
        }
        self.touch_motion(key, point);
    }
    fn release_pen(&mut self, id: u32) -> bool {
        let had_contact = self
            .input
            .contact
            .is_some_and(|contact| contact.source == Source::Pen(id));
        self.end(Source::Pen(id));
        if let Some(pen) = self.input.pens.get_mut(&id) {
            pen.finish();
        }
        if self.input.pen_proximity.get(&id) == Some(&PenPresence::Contact) {
            self.input.pen_proximity.remove(&id);
        }
        had_contact
    }

    fn note_pen(&mut self, id: u32, presence: PenPresence) {
        use std::collections::btree_map::Entry;
        match self.input.pen_proximity.entry(id) {
            Entry::Vacant(entry) => {
                entry.insert(presence);
                self.discard_touches();
            }
            Entry::Occupied(mut entry)
                if presence == PenPresence::Proximity && *entry.get() == PenPresence::Contact =>
            {
                entry.insert(presence);
            }
            Entry::Occupied(_) => {}
        }
    }

    fn track_pen_sample(&mut self, id: u32, state: SDL_PenInputFlags) {
        if state & SDL_PEN_INPUT_DOWN != 0 {
            self.note_pen(id, PenPresence::Contact);
        } else if self.pen_hover_reliable {
            self.note_pen(id, PenPresence::Proximity);
        }
    }

    // Device proximity is independent of the current tool or modal picker.
    fn track_pen(&mut self, event: PenEvent) {
        match event {
            PenEvent::Proximity(p) if p.r#type == SDL_EVENT_PEN_PROXIMITY_OUT => {
                self.end(Source::Pen(p.which.0));
                self.input.pens.remove(&p.which.0);
                self.input.pen_proximity.remove(&p.which.0);
            }
            PenEvent::Proximity(p) => {
                // SDL XInput2 can report a windowless proximity-in at device
                // registration even when the driver has no proximity sensor.
                if self.pen_hover_reliable || p.windowID.0 != 0 {
                    self.note_pen(p.which.0, PenPresence::Proximity);
                }
            }
            PenEvent::Tip(p) if p.down => self.note_pen(p.which.0, PenPresence::Contact),
            PenEvent::Tip(p) => {
                self.release_pen(p.which.0);
            }
            PenEvent::Motion(p) => self.track_pen_sample(p.which.0, p.pen_state),
            PenEvent::Axis(p) => self.track_pen_sample(p.which.0, p.pen_state),
        }
    }

    fn apply_pen_sample(&mut self, id: u32, timestamp: u64, x: f32, y: f32) {
        let pen = self.input.pens.entry(id).or_default();
        let Some(point) = pen.point(x, y) else {
            return;
        };
        let measured = pen.has_pressure;
        if let Some(pending) = pen.pending_down.take() {
            // A same-timestamp SDL Cocoa sample carries the current position.
            let initial = pending.point.filter(|_| pending.timestamp != timestamp);
            self.begin_pen(id, initial.unwrap_or(point), pending.eraser, measured);
            if initial.is_none() {
                return;
            }
        }
        self.pen_motion(Source::Pen(id), point, measured);
    }

    fn pen_event(&mut self, event: PenEvent, overlay: SDL_WindowID) {
        if let PenEvent::Tip(tip) = event
            && !tip.down
        {
            let id = tip.which.0;
            if tip.windowID == overlay
                && let Some(pen) = self.input.pens.get_mut(&id)
            {
                let point = pen.point(tip.x, tip.y);
                let measured = pen.has_pressure;
                if let Some(pending) = pen.pending_down.take()
                    && let Some(start) = pending.point.or(point)
                {
                    self.begin_pen(id, start, pending.eraser, measured);
                }
                if let Some(point) = point {
                    self.pen_motion(Source::Pen(id), point, measured);
                }
            }
            self.release_pen(id);
            return;
        }

        self.track_pen(event);
        match event {
            PenEvent::Tip(tip) if tip.windowID == overlay => {
                let id = tip.which.0;
                let pen = *self.input.pens.entry(id).or_default();
                let point = pen.point(tip.x, tip.y);
                // SDL Cocoa sends PEN_DOWN before the coordinates for the
                // same NSEvent. Also wait if a backend supplied invalid x/y.
                if let Some(point) =
                    point.filter(|_| !cfg!(target_os = "macos") || tip.timestamp == 0)
                {
                    self.begin_pen(id, point, tip.eraser, pen.has_pressure);
                } else {
                    self.end(Source::Pen(id));
                    self.input.pens.entry(id).or_default().pending_down = Some(PendingPenDown {
                        timestamp: tip.timestamp,
                        point,
                        eraser: tip.eraser,
                    });
                }
            }
            PenEvent::Axis(axis) if axis.windowID == overlay => {
                let id = axis.which.0;
                if axis.value.is_finite() {
                    let pen = self.input.pens.entry(id).or_default();
                    match axis.axis {
                        SDL_PEN_AXIS_PRESSURE => {
                            pen.pressure = axis.value.clamp(0., 1.);
                            pen.has_pressure = pen.down
                                || axis.pen_state & SDL_PEN_INPUT_DOWN != 0
                                || pen.pressure > 0.;
                        }
                        SDL_PEN_AXIS_XTILT => pen.tilt[0] = axis.value.clamp(-90., 90.),
                        SDL_PEN_AXIS_YTILT => pen.tilt[1] = axis.value.clamp(-90., 90.),
                        _ => {}
                    }
                }
                self.apply_pen_sample(id, axis.timestamp, axis.x, axis.y);
            }
            PenEvent::Motion(motion) if motion.windowID == overlay => {
                self.apply_pen_sample(motion.which.0, motion.timestamp, motion.x, motion.y);
            }
            _ => {}
        }
    }

    fn event(&mut self, e: &SDL_Event, overlay: SDL_WindowID, size: [f32; 2]) {
        let ty = event_type(e);
        if let Some(pen) = PenEvent::read(e, ty) {
            self.pen_event(pen, overlay);
            return;
        }
        match ty {
            SDL_EVENT_MOUSE_BUTTON_DOWN | SDL_EVENT_MOUSE_BUTTON_UP => {
                let Some(b) = mouse_button_event(e).filter(|b| {
                    b.windowID == overlay
                        && b.which != SDL_PEN_MOUSEID
                        && b.which != SDL_TOUCH_MOUSEID
                }) else {
                    return;
                };
                let source = Source::Mouse(b.button);
                let point = Point::new(b.x, b.y, 1., [0.; 2]);
                if ty == SDL_EVENT_MOUSE_BUTTON_UP {
                    self.motion(source, point);
                    self.end(source);
                } else if b.button == RIGHT_BUTTON
                    || (b.button == LEFT_BUTTON
                        && self
                            .input
                            .contact
                            .is_none_or(|c| c.source != Source::Mouse(RIGHT_BUTTON)))
                {
                    self.begin(source, point, b.button == RIGHT_BUTTON);
                }
            }
            SDL_EVENT_MOUSE_MOTION => {
                if let Some(m) = real_mouse_motion(e).filter(|m| m.windowID == overlay)
                    && let Some(contact) = self.input.contact
                    && matches!(contact.source, Source::Mouse(_))
                {
                    self.motion(contact.source, Point::new(m.x, m.y, 1., [0.; 2]));
                }
            }
            SDL_EVENT_FINGER_DOWN
            | SDL_EVENT_FINGER_MOTION
            | SDL_EVENT_FINGER_UP
            | SDL_EVENT_FINGER_CANCELED => {
                if let Some(finger) = finger_event(e) {
                    if ty == SDL_EVENT_FINGER_CANCELED || finger.windowID == overlay {
                        self.touch_event(finger, size);
                    } else if ty == SDL_EVENT_FINGER_UP {
                        // The release coordinates are local to a different window.
                        self.finish_touch(TouchKey::from(finger));
                    }
                }
            }
            SDL_EVENT_WINDOW_FOCUS_LOST if window_event_id(e) == Some(overlay) => {
                if !self.multi {
                    self.discard_touches();
                }
                self.finish_contact();
                self.reset_pens();
                self.input
                    .pen_proximity
                    .retain(|_, presence| *presence == PenPresence::Proximity);
            }
            SDL_EVENT_WINDOW_MOUSE_LEAVE
                if window_event_id(e) == Some(overlay)
                    && self
                        .input
                        .contact
                        .is_some_and(|contact| matches!(contact.source, Source::Mouse(_))) =>
            {
                self.finish_contact();
            }
            _ => {}
        }
    }
    fn keyboard(&mut self, e: &SDL_Event, toolbar_keyboard: bool) -> Commands {
        let mut c = Commands::default();
        if event_type(e) != SDL_EVENT_KEY_DOWN {
            return c;
        }
        let Some(k) = key_event(e) else {
            return c;
        };
        if k.repeat {
            return c;
        }
        let m = gui::modifiers(k.r#mod);
        if toolbar_keyboard || self.input.text.editing() {
            return c;
        }
        if self.tool.is_text() && !self.pass && !self.hidden && !m.command && self.text_key(k.key) {
            c.redraw_canvas = true;
            return c;
        }
        if k.key == SDLK_ESCAPE {
            if self.input.contact.is_some() || !self.input.touches.is_empty() {
                self.reset_contacts();
            } else {
                self.use_mouse();
                c.mode = true
            }
            return c;
        }
        if m.command {
            match k.key {
                SDLK_Z if m.shift => self.change_history(HistoryAction::Redo),
                SDLK_Z => self.change_history(HistoryAction::Undo),
                SDLK_Y => self.change_history(HistoryAction::Redo),
                SDLK_S if m.shift => self.export(),
                SDLK_S => self.save(),
                SDLK_O => self.load(),
                SDLK_Q => c.quit = true,
                _ => {}
            }
            return c;
        }
        match k.key {
            SDLK_SPACE => {
                self.toggle_mouse();
                c.mode = true
            }
            SDLK_H => {
                self.finish_all_contacts();
                self.hidden = !self.hidden;
                c.mode = true
            }
            SDLK_P | SDLK_B | SDLK_M | SDLK_L | SDLK_A | SDLK_R | SDLK_O | SDLK_E | SDLK_K
            | SDLK_T | SDLK_V => {
                let tool = match k.key {
                    SDLK_B => Tool::Pencil,
                    SDLK_M => Tool::Marker,
                    SDLK_L => Tool::Line,
                    SDLK_A => Tool::Arrow,
                    SDLK_R => Tool::Rectangle,
                    SDLK_O => Tool::Ellipse,
                    SDLK_E => Tool::Eraser,
                    SDLK_K => Tool::Laser,
                    SDLK_T => Tool::Text,
                    SDLK_V => Tool::Select,
                    _ => Tool::Pen,
                };
                self.use_tool(tool);
                c.mode = true;
            }
            SDLK_1 => c.redraw_canvas = self.select_preset(PRESETS[0]),
            SDLK_2 => c.redraw_canvas = self.select_preset(PRESETS[1]),
            SDLK_3 => c.redraw_canvas = self.select_preset(PRESETS[2]),
            SDLK_4 => c.redraw_canvas = self.select_preset(PRESETS[3]),
            _ => {}
        }
        c
    }
    fn save(&mut self) {
        self.finish_all_contacts();
        let p = PathBuf::from(&self.path);
        let result = if p == self.save_path {
            Err(text("Choose a different file for manual saves.")
                .get(self.language)
                .into())
        } else {
            self.pages.save(&self.history, &p)
        };
        match result {
            Ok(()) => self.status = text("Saved").detail(p.display()),
            Err(e) => self.status = text("Save failed").detail(e),
        }
    }
    fn save_session(&mut self) -> Result<(), String> {
        self.pages.save(&self.history, &self.save_path)?;
        self.pages.mark_saved(&mut self.history);
        Ok(())
    }
    fn remove_resume_file(&self) -> Result<(), String> {
        match std::fs::remove_file(&self.save_path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
    fn finish_session(&mut self) -> Result<(), String> {
        match self.preferences.restore_session {
            Some(true) => {
                self.finish_all_contacts();
                if self.pages.needs_save(&self.history) {
                    self.save_session()
                        .map_err(|e| format!("Autosave on exit: {e}"))?;
                }
                Ok(())
            }
            Some(false) => self
                .remove_resume_file()
                .map_err(|e| format!("Clearing the last session on exit: {e}")),
            // Upgrades can have a saved file from the old implicit default.
            // Leave it available for recovery until the user makes a choice.
            None => Ok(()),
        }
    }
    fn load(&mut self) {
        self.finish_all_contacts();
        let p = PathBuf::from(&self.path);
        match self.pages.load(&mut self.history, &p, false) {
            Ok(0) => self.status = text("Session loaded").into(),
            Ok(pending) => self.status = pending_pages(pending),
            Err(e) => self.status = text("Open failed").detail(e),
        }
    }
    fn export(&mut self) {
        self.stop();
        let p = PathBuf::from(&self.path).with_extension("svg");
        let result = export::svg(self.history.document(), &self.text_fonts).and_then(|data| {
            p.parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(&p, data))
                .map_err(|error| error.to_string())
        });
        match result {
            Ok(()) => self.status = text("Exported").detail(p.display()),
            Err(e) => self.status = text("Export failed").detail(e),
        }
    }

    fn install_annotation_font(&mut self, source: &Path, destination: &Path) -> bool {
        match self.text_fonts.install(source, destination) {
            Ok(()) => {
                self.status = text("Annotation font updated").into();
                true
            }
            Err(error) => {
                self.status = text("Could not use the annotation font").detail(error);
                false
            }
        }
    }
    fn select_preset(&mut self, rgb: [u8; 3]) -> bool {
        self.select_color(InkColor::from_rgb8(rgb).converted(self.color.space))
    }
    fn select_color(&mut self, color: InkColor) -> bool {
        self.hex_entry = crate::color::HexEntry::new(color);
        self.apply_color(color)
    }
    fn apply_color(&mut self, color: InkColor) -> bool {
        self.color = color;
        self.recolor_text(color)
    }
}
fn pending_pages(count: usize) -> Status {
    text("Saved pages awaiting a matching display").detail(count)
}

fn state_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("OVERINK_STATE_DIR") {
        return PathBuf::from(p);
    }
    #[cfg(target_os = "windows")]
    if let Some(p) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(p).join("OverInk");
    }
    #[cfg(target_os = "macos")]
    if let Some(p) = std::env::var_os("HOME") {
        return PathBuf::from(p).join("Library/Application Support/OverInk");
    }
    if let Some(p) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(p).join("overink");
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local/state/overink")
}
fn mouse_released() -> bool {
    crate::sdl::mouse_buttons_released()
}

fn wait_for_events(event: &mut SDL_Event, timeout: Duration) -> bool {
    let milliseconds = timeout.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128);
    milliseconds > 0 && crate::sdl::wait_for_event(event, milliseconds as i32)
}

// Optional, five-second counters for locating event storms and idle redraws
// without adding a profiler dependency or logging on every frame.
#[derive(Default)]
struct PerformanceCounts {
    iterations: u64,
    events: u64,
    window_events: u64,
    motion_events: u64,
    toolbar_frames: u64,
    canvas_frames: u64,
    toolbar_ui_time: Duration,
    toolbar_shape_updates: u64,
    toolbar_shape_time: Duration,
    toolbar_swap_time: Duration,
    toolbar_present_time: Duration,
    canvas_present_time: Duration,
    canvas_ink_time: Duration,
    canvas_text_ui_time: Duration,
    canvas_text_geometry_time: Duration,
    canvas_static_text_time: Duration,
    canvas_swap_time: Duration,
    keyboard_canvas_frames: u64,
    keyboard_canvas_time: Duration,
    frame_sleeps: u64,
    event_waits: u64,
}

struct PerformanceMonitor {
    started: Instant,
    counts: PerformanceCounts,
}

impl PerformanceMonitor {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            counts: PerformanceCounts::default(),
        }
    }

    fn event(&mut self, ty: SDL_EventType) {
        self.counts.events += 1;
        if (SDL_EVENT_WINDOW_FIRST..=SDL_EVENT_WINDOW_LAST).contains(&ty) {
            self.counts.window_events += 1;
        } else if matches!(
            ty,
            SDL_EVENT_MOUSE_MOTION | SDL_EVENT_PEN_MOTION | SDL_EVENT_FINGER_MOTION
        ) {
            self.counts.motion_events += 1;
        }
    }

    fn report(&mut self) {
        if self.started.elapsed() < Duration::from_secs(5) {
            return;
        }
        let c = &self.counts;
        eprintln!(
            "OverInk perf/5s: loops={} events={} window={} motion={} toolbar={} canvas={} toolbar_ui_ms={:.1} toolbar_shapes={} toolbar_shape_ms={:.1} toolbar_swap_ms={:.1} toolbar_present_ms={:.1} canvas_present_ms={:.1} ink_ms={:.1} text_ui_ms={:.1} text_geometry_ms={:.1} static_text_ms={:.1} swap_ms={:.1} osk_canvas={} osk_canvas_ms={:.1} frame_sleep={} event_wait={}",
            c.iterations,
            c.events,
            c.window_events,
            c.motion_events,
            c.toolbar_frames,
            c.canvas_frames,
            c.toolbar_ui_time.as_secs_f64() * 1000.,
            c.toolbar_shape_updates,
            c.toolbar_shape_time.as_secs_f64() * 1000.,
            c.toolbar_swap_time.as_secs_f64() * 1000.,
            c.toolbar_present_time.as_secs_f64() * 1000.,
            c.canvas_present_time.as_secs_f64() * 1000.,
            c.canvas_ink_time.as_secs_f64() * 1000.,
            c.canvas_text_ui_time.as_secs_f64() * 1000.,
            c.canvas_text_geometry_time.as_secs_f64() * 1000.,
            c.canvas_static_text_time.as_secs_f64() * 1000.,
            c.canvas_swap_time.as_secs_f64() * 1000.,
            c.keyboard_canvas_frames,
            c.keyboard_canvas_time.as_secs_f64() * 1000.,
            c.frame_sleeps,
            c.event_waits,
        );
        self.started = Instant::now();
        self.counts = PerformanceCounts::default();
    }
}

pub struct Options {
    pub board: bool,
    pub x11: bool,
    pub sdr: bool,
    pub display: usize,
    pub smoke: bool,
}
fn capture_visibility(
    canvases: &mut [canvas::Canvas],
    toolbar: &Window,
    tooltips: &mut crate::toolbar::Tooltips,
    toolbar_hidden: &mut bool,
    hide_all: bool,
    screenshot_active: bool,
) -> Result<bool, String> {
    if hide_all {
        for canvas in canvases.iter_mut().filter(|canvas| canvas.visible) {
            canvas.show(toolbar, false)?;
        }
    }
    let hide = hide_all || screenshot_active;
    if hide == *toolbar_hidden {
        return Ok(false);
    }
    tooltips.clear();
    toolbar.show(!hide)?;
    *toolbar_hidden = hide;
    for canvas in canvases {
        canvas.guard_dirty = true;
    }
    Ok(true)
}

fn handle_screenshot_event(
    app: &mut App,
    event: &SDL_Event,
    ty: SDL_EventType,
    canvases: &mut [canvas::Canvas],
) -> bool {
    let screenshot = &mut app.screenshot;
    if !screenshot.active() {
        return false;
    }
    if ty == SDL_EVENT_KEY_DOWN
        && key_event(event).is_some_and(|key| !key.repeat && key.key == SDLK_ESCAPE)
    {
        screenshot.cancel();
        for canvas in canvases {
            canvas.invalidate(DirtyReason::Overlay);
            canvas.suspend_text_input();
        }
        return true;
    }
    if let Some(canvas) = canvases
        .iter_mut()
        .find(|canvas| screenshot.targets(canvas.window.id))
    {
        let on_canvas = event_window(event, ty) == Some(canvas.window.id);
        let contact_cancelled =
            matches!(ty, SDL_EVENT_FINGER_CANCELED | SDL_EVENT_PEN_PROXIMITY_OUT)
                || !on_canvas && matches!(ty, SDL_EVENT_FINGER_UP | SDL_EVENT_PEN_UP);
        if on_canvas || contact_cancelled {
            canvas.invalidate_if(
                screenshot.event(
                    event,
                    &canvas.window,
                    app.touch_enabled && app.input.pen_proximity.is_empty(),
                ),
                DirtyReason::Overlay,
            );
        }
        if screenshot.ready()
            && (on_canvas || contact_cancelled)
            && (ty != SDL_EVENT_FINGER_DOWN
                || (app.touch_enabled && app.input.pen_proximity.is_empty()))
            && !(ty == SDL_EVENT_MOUSE_MOTION
                && !canvas.pending_screenshot_input()
                && screenshot.ignores_hover_motion(event, mouse_released()))
        {
            let changed = canvas.screenshot_event(event);
            canvas.invalidate_if(changed, DirtyReason::Overlay);
        }
    }
    false
}

fn update_preferences(
    app: &mut App,
    path: &Path,
    mut previous: Preferences,
    reset_screenshot_folder: bool,
    multi_supported: bool,
) -> bool {
    if reset_screenshot_folder {
        previous.screenshot_folder = app.preferences.screenshot_folder.take();
    }
    if let Err(error) = app.preferences.save(path) {
        if !reset_screenshot_folder {
            previous.screenshot_folder = app.preferences.screenshot_folder.take();
        }
        app.preferences = previous;
        app.status = text("Settings save failed").detail(error);
        return false;
    }
    app.language = app.preferences.language.unwrap_or_else(Language::system);
    if previous.restore_session != app.preferences.restore_session {
        let result = if app.preferences.restores_session() {
            // A saved file from the previous implicit default may still
            // exist. Preserve it when enabling recovery on a fresh canvas.
            if previous.restore_session.is_none()
                && app.save_path.is_file()
                && !app.pages.needs_save(&app.history)
            {
                Ok(())
            } else {
                app.save_session()
            }
        } else {
            app.remove_resume_file()
        };
        if let Err(error) = result {
            app.status = text("Last session update failed").detail(error);
        }
    }
    if previous.wayland != app.preferences.wayland {
        app.status = text("Restart OverInk to switch the display backend.").into();
    }
    let multi = multi_supported && app.preferences.per_display_windows;
    if multi != app.multi {
        app.finish_all_contacts();
        app.parked_input.clear();
        app.multi = multi;
        true
    } else {
        false
    }
}

#[cfg(target_os = "linux")]
impl App {
    fn update_gnome_guide(
        &mut self,
        commands: &mut Commands,
        previous_wayland: bool,
        smoke: bool,
    ) -> bool {
        use crate::gnome::{Decision, Guide};

        if let Some(action) = commands.gnome_action.take() {
            commands.preferences = true;
            let decision = self.gnome_guide.as_mut().and_then(|guide| {
                guide
                    .act(action)
                    .or_else(|| matches!(guide, Guide::Relogin).then_some(Decision::Relogin))
            });
            if let Some(decision) = decision {
                self.gnome_guide = None;
                self.preferences.wayland = decision != Decision::XWayland;
            }
            return decision == Some(Decision::Relogin);
        }
        if commands.preferences
            && self.preferences.wayland
            && !previous_wayland
            && !smoke
            && crate::gnome::in_wayland_session()
            && let Some(guide) = Guide::check()
        {
            if matches!(guide, Guide::Relogin) {
                return true;
            }
            self.preferences.wayland = false;
            self.gnome_guide = Some(guide);
        }
        false
    }
}

/// Drains temporary Objective-C objects at the end of each scope on macOS.
fn with_autorelease_pool<T>(f: impl FnOnce() -> T) -> T {
    #[cfg(target_os = "macos")]
    {
        objc2::rc::autoreleasepool(|_| f())
    }
    #[cfg(not(target_os = "macos"))]
    {
        f()
    }
}

pub fn run(options: Options) -> Result<(), String> {
    // Keep an outer pool alive through native shutdown, including early errors.
    with_autorelease_pool(|| run_inner(options))
}

const HOVER_FRAME_PERIOD: Duration = Duration::from_nanos(1_000_000_000_u64.div_ceil(60));
const UI_FRAME_PERIOD: Duration = Duration::from_nanos(1_000_000_000_u64.div_ceil(90));

fn run_inner(options: Options) -> Result<(), String> {
    let base = state_dir();
    let preferences_path = base.join("ui.json");
    let preferences = Preferences::load(&preferences_path);
    #[cfg(target_os = "linux")]
    let (runtime, preferences, gnome_status) =
        crate::gnome::start_video(preferences, &preferences_path, options.x11, options.smoke)?;
    #[cfg(not(target_os = "linux"))]
    let runtime =
        with_autorelease_pool(|| Runtime::new(options.x11, preferences.wayland, options.smoke))?;
    let video = crate::sdl::driver();
    #[cfg(target_os = "windows")]
    let overlay_order = (!options.smoke).then(crate::native::OverlayOrderMonitor::start);
    let wayland = video == "wayland";
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    let mut place_kwin_toolbar = wayland && !options.smoke && crate::kwin::active();
    let window = with_autorelease_pool(|| {
        Window::new(&runtime, "OverInk - canvas", 1100, 720, !options.smoke)
    })?;
    let mut topology = crate::display::Topology::new(video);
    let displays = with_autorelease_pool(|| topology.connected()).unwrap_or_default();
    let xwayland = crate::background::is_xwayland(video);
    let mut app = with_autorelease_pool(|| {
        App::new(
            options.board || options.smoke,
            options.display,
            displays,
            &base,
            preferences,
        )
    });
    app.pen_hover_reliable = video != "x11";
    #[cfg(target_os = "linux")]
    if let Some(status) = gnome_status {
        app.status = status;
    }
    app.multi = app.preferences.per_display_windows && !wayland && !options.smoke;
    let mut canvases = vec![with_autorelease_pool(|| {
        canvas::Canvas::new(window, app.displays.get(app.display), &options)
    })?];
    let toolbar = with_autorelease_pool(|| Window::toolbar(&runtime))?;
    // With NSIsTouchNative set, AppKit no longer synthesizes mouse clicks for
    // direct touches. The separate toolbar is an SDL window too, so it needs
    // the same direct-touch bridge as every canvas.
    #[cfg(target_os = "macos")]
    let _toolbar_direct_touch = if options.smoke {
        None
    } else {
        match crate::native::macos::DirectTouchMonitor::install(&toolbar) {
            Ok(monitor) => monitor,
            Err(error) => {
                eprintln!("OverInk: toolbar direct touch unavailable: {error}");
                None
            }
        }
    };
    #[cfg(target_os = "macos")]
    let pencil_mode = match crate::native::macos::PencilModeMonitor::install() {
        Ok(monitor) => Some(monitor),
        Err(error) => {
            eprintln!("OverInk: Sidecar Apple Pencil double-tap unavailable: {error}");
            None
        }
    };
    if !options.smoke {
        let _ = with_autorelease_pool(|| toolbar.arrange_toolbar(false, app.pages.active));
        with_autorelease_pool(|| {
            canvas::reconcile(&mut canvases, &mut app, &toolbar, &options, &runtime)
        })?;
    }
    let toolbar_render = with_autorelease_pool(|| Renderer::new(&toolbar, true))
        .map_err(|error| format!("Creating the toolbar renderer on {video} failed ({error})"))?;
    let mut gui = with_autorelease_pool(gui::Gui::new);
    let mut mark = with_autorelease_pool(|| crate::toolbar::brand(&gui.ctx));
    let mut toolbar_color = ColorManager::default();
    with_autorelease_pool(|| toolbar_color.refresh(&toolbar, toolbar_render.extended));
    for canvas in &mut canvases {
        with_autorelease_pool(|| canvas.show(&toolbar, options.smoke || !app.suspended))?;
    }
    with_autorelease_pool(|| toolbar.show(true))
        .map_err(|error| format!("Showing the toolbar on {video} failed ({error})"))?;
    if !options.smoke && !wayland {
        let _ = with_autorelease_pool(|| toolbar.arrange_toolbar(false, app.pages.active));
    }
    with_autorelease_pool(|| toolbar.raise());
    if options.smoke {
        app.history = History::default();
        with_autorelease_pool(|| smoke_text_history(&mut app, &mut canvases[0]))?;
        with_autorelease_pool(|| smoke_events(&mut app, canvases[0].window.id))?;
    }
    let mut picker = crate::picker::Picker::default();
    let mut file_dialog = FileDialog::new();
    let annotation_font_path = base.join("annotation-font");
    let mut tooltips = crate::toolbar::Tooltips::default();
    let mut toolbar_hidden = false;
    let mut toolbar_expanded = false;
    let mut toolbar_shape_size = None;
    let mut running = true;
    let mut frame = 0;
    let mut last_displays = Instant::now();
    let mut controller_display = None;
    let mut follow_controller = false;
    let mut requested_display = None;
    let mut topology_dirty = !options.smoke;
    let mut connected: BTreeSet<_> = app.displays.iter().map(|d| d.id).collect();
    let mut pacer = FramePacer::new(app.frame_rate, app.refresh_hz(), Instant::now());
    let mut next_hover_frame: Option<Instant> = None;
    let mut appearance = ThemeMonitor::default();
    let mut toolbar_dirty = true;
    let mut toolbar_repaint_at: Option<Instant> = None;
    let mut toolbar_text_input = false;
    let mut restore_toolbar_focus = false;
    let mut text_focus = text::ToolbarTextFocus::default();
    let mut text_pick = None;
    let mut performance = std::env::var_os("OVERINK_PROFILE").map(|_| PerformanceMonitor::new());
    let mut event = SDL_Event::default();
    let mut event_ready = false;
    while running {
        with_autorelease_pool(|| -> Result<(), String> {
            let iteration_started = Instant::now();
            let mut saw_passive_mouse_motion = false;
            let mut only_mouse_motion = true;
            if let Some(monitor) = &mut performance {
                monitor.counts.iterations += 1;
            }
            let mut disconnected = BTreeSet::new();
            let mut controller_scale_changed = false;
            let mut controller_moved = false;
            let mut controller_bounds_changed = false;
            let mut toolbar_color_changed = false;
            let mut mode_changed = false;
            #[cfg(target_os = "windows")]
            let mut overlay_order_lost = false;
            // Keep the rest of this event batch modal even if Escape ends the screenshot.
            let screenshot_owns_input = app.screenshot.active();
            // Handle a waited event before SDL can recycle its text payload.
            while std::mem::take(&mut event_ready) || poll_event(&mut event) {
                let ty = event_type(&event);
                #[cfg(target_os = "windows")]
                if overlay_order
                    .as_ref()
                    .is_some_and(|monitor| monitor.changed(ty))
                {
                    overlay_order_lost = true;
                    only_mouse_motion = false;
                    continue;
                }
                let motion = real_mouse_motion(&event);
                if motion.is_some_and(|motion| motion.state.0 == 0) {
                    saw_passive_mouse_motion = true;
                } else {
                    only_mouse_motion = false;
                }
                if let Some(monitor) = &mut performance {
                    monitor.event(ty);
                }
                if ty == SDL_EVENT_QUIT {
                    running = false;
                    break;
                }
                if ty == SDL_EVENT_LOCALE_CHANGED && app.preferences.language.is_none() {
                    app.language = Language::system();
                    tooltips.clear();
                    toolbar_dirty = true;
                }
                if (SDL_EVENT_DISPLAY_FIRST..=SDL_EVENT_DISPLAY_LAST).contains(&ty) {
                    // Dock, taskbar and panel changes do not alter display
                    // topology. Only invalidate the cached keyboard constraint;
                    // avoid rediscovering displays or reconciling ink canvases.
                    if ty != SDL_EVENT_DISPLAY_USABLE_BOUNDS_CHANGED {
                        topology_dirty = !options.smoke;
                        topology.invalidate();
                    }
                    for canvas in &mut canvases {
                        canvas.invalidate_keyboard_work_area();
                    }
                    if ty == SDL_EVENT_DISPLAY_REMOVED
                        && let Some(display) = removed_display_id(&event)
                    {
                        disconnected.insert(display);
                    }
                }
                if (SDL_EVENT_WINDOW_FIRST..=SDL_EVENT_WINDOW_LAST).contains(&ty) {
                    let id = window_event_id(&event).unwrap_or(SDL_WindowID(0));
                    let bounds_changed = matches!(
                        ty,
                        SDL_EVENT_WINDOW_MOVED
                            | SDL_EVENT_WINDOW_DISPLAY_CHANGED
                            | SDL_EVENT_WINDOW_DISPLAY_SCALE_CHANGED
                            | SDL_EVENT_WINDOW_RESIZED
                            | SDL_EVENT_WINDOW_PIXEL_SIZE_CHANGED
                            | SDL_EVENT_WINDOW_SHOWN
                            | SDL_EVENT_WINDOW_HIDDEN
                    );
                    let surface_changed = matches!(
                        ty,
                        SDL_EVENT_WINDOW_DISPLAY_CHANGED
                            | SDL_EVENT_WINDOW_DISPLAY_SCALE_CHANGED
                            | SDL_EVENT_WINDOW_PIXEL_SIZE_CHANGED
                            | SDL_EVENT_WINDOW_HDR_STATE_CHANGED
                            | SDL_EVENT_WINDOW_ICCPROF_CHANGED
                    );
                    let redraw = bounds_changed
                        || surface_changed
                        || matches!(ty, SDL_EVENT_WINDOW_EXPOSED | SDL_EVENT_WINDOW_RESTORED);
                    if id == toolbar.id {
                        if ty == SDL_EVENT_WINDOW_CLOSE_REQUESTED {
                            running = false;
                            break;
                        }
                        if bounds_changed {
                            tooltips.clear();
                            controller_bounds_changed = true;
                        }
                        if matches!(
                            ty,
                            SDL_EVENT_WINDOW_DISPLAY_CHANGED
                                | SDL_EVENT_WINDOW_DISPLAY_SCALE_CHANGED
                                | SDL_EVENT_WINDOW_PIXEL_SIZE_CHANGED
                        ) {
                            toolbar.refresh_toolbar_grip();
                        }
                        let moved = matches!(
                            ty,
                            SDL_EVENT_WINDOW_MOVED | SDL_EVENT_WINDOW_DISPLAY_CHANGED
                        );
                        controller_moved |= moved;
                        controller_scale_changed |= ty == SDL_EVENT_WINDOW_DISPLAY_SCALE_CHANGED;
                        topology_dirty |= !options.smoke && (moved || controller_scale_changed);
                        toolbar_dirty |= redraw;
                        toolbar_color_changed |= matches!(
                            ty,
                            SDL_EVENT_WINDOW_DISPLAY_CHANGED
                                | SDL_EVENT_WINDOW_HDR_STATE_CHANGED
                                | SDL_EVENT_WINDOW_ICCPROF_CHANGED
                        );
                        #[cfg(target_os = "windows")]
                        {
                            overlay_order_lost |= matches!(
                                ty,
                                SDL_EVENT_WINDOW_FOCUS_LOST
                                    | SDL_EVENT_WINDOW_SHOWN
                                    | SDL_EVENT_WINDOW_RESTORED
                            );
                        }
                        if matches!(
                            ty,
                            SDL_EVENT_WINDOW_FOCUS_GAINED | SDL_EVENT_WINDOW_FOCUS_LOST
                        ) && app.input.text.editing()
                        {
                            app.input.text.saw_input_focus();
                            let index = canvas::active_index(&canvases, app.pages.active);
                            canvases[index].invalidate(DirtyReason::Overlay);
                        }
                    } else if let Some(canvas) =
                        canvases.iter_mut().find(|canvas| canvas.window.id == id)
                    {
                        topology_dirty |= ty == SDL_EVENT_WINDOW_DISPLAY_CHANGED && !options.smoke;
                        canvas.guard_dirty |= bounds_changed;
                        if bounds_changed {
                            canvas.invalidate_keyboard_work_area();
                        }
                        canvas.invalidate_if(redraw, DirtyReason::Overlay);
                        if surface_changed {
                            canvas.surface_changed();
                            toolbar_dirty = true;
                        }
                        #[cfg(target_os = "windows")]
                        {
                            overlay_order_lost |= matches!(
                                ty,
                                SDL_EVENT_WINDOW_FOCUS_LOST
                                    | SDL_EVENT_WINDOW_FOCUS_GAINED
                                    | SDL_EVENT_WINDOW_SHOWN
                                    | SDL_EVENT_WINDOW_RESTORED
                            );
                        }
                        #[cfg(not(target_os = "windows"))]
                        if matches!(ty, SDL_EVENT_WINDOW_SHOWN | SDL_EVENT_WINDOW_FOCUS_GAINED) {
                            canvas.keep_toolbar_above(&toolbar);
                        }
                        if ty == SDL_EVENT_WINDOW_CLOSE_REQUESTED {
                            if app.screenshot.active() {
                                app.screenshot.abandon();
                                restore_toolbar_focus = true;
                            }
                            app.finish_all_contacts();
                            app.hidden = true;
                            mode_changed = true;
                            toolbar_dirty = true;
                        }
                    } else if matches!(
                        ty,
                        SDL_EVENT_WINDOW_EXPOSED | SDL_EVENT_WINDOW_PIXEL_SIZE_CHANGED
                    ) {
                        tooltips.expose(id, &toolbar_color);
                    }
                }
                if matches!(
                    ty,
                    SDL_EVENT_RENDER_TARGETS_RESET | SDL_EVENT_RENDER_DEVICE_RESET
                ) {
                    let id = render_reset_window_id(&event).unwrap_or(SDL_WindowID(0));
                    for canvas in canvases
                        .iter_mut()
                        .filter(|canvas| id.0 == 0 || canvas.window.id == id)
                    {
                        canvas.renderer_reset();
                    }
                    if id.0 == 0 || id == toolbar.id {
                        // Canvas and toolbar own different SDL renderers. The
                        // toolbar egui atlas/brand/tooltip textures must be rebuilt.
                        // Replacing Gui drops its owned atlas textures while
                        // the original SDL renderer is still alive.
                        gui = gui::Gui::new();
                        mark = crate::toolbar::brand(&gui.ctx);
                        tooltips.renderer_reset();
                        toolbar_text_input = false;
                        toolbar_repaint_at = None;
                        toolbar_dirty = true;
                    } else {
                        tooltips.renderer_reset_window(id);
                    }
                    app.for_each_page(|page| page.input.text.refocus());
                }

                let pen = PenEvent::read(&event, ty);
                if screenshot_owns_input {
                    // Keep pen proximity and palm rejection current even while
                    // screenshot selection owns the event batch.
                    if let Some(pen) = pen {
                        app.for_each_page(|page| page.track_pen(pen));
                        if !app.input.pen_proximity.is_empty()
                            && app.screenshot.reject_touch_drag()
                            && let Some(canvas) = canvases
                                .iter_mut()
                                .find(|canvas| app.screenshot.targets(canvas.window.id))
                        {
                            canvas.invalidate(DirtyReason::Overlay);
                        }
                    }
                    // SDL owns the native dialog's input and delivers its result through
                    // the callback. Keep OverInk's drawing and shortcuts modal.
                    if !file_dialog.pending() {
                        let cancelled =
                            handle_screenshot_event(&mut app, &event, ty, &mut canvases);
                        mode_changed |= cancelled;
                        restore_toolbar_focus |= cancelled;
                    }
                    continue;
                }

                let id = event_window(&event, ty);
                let active = canvas::active_index(&canvases, app.pages.active);
                let was_picking = picker.active();
                picker.event(&event, &canvases[active].window, &toolbar);
                if ty == SDL_EVENT_MOUSE_MOTION && id == Some(toolbar.id) {
                    if !file_dialog.pending()
                        && let Some(motion) = motion
                    {
                        gui.toolbar_motion(motion);
                    }
                    continue;
                }
                // Outside the toolbar, passive motion has no consumer in ink or
                // passthrough mode. The picker has already seen the packet.
                if ty == SDL_EVENT_MOUSE_MOTION
                    && id != Some(toolbar.id)
                    && (app.pass || !app.tool.is_text())
                    && !app.has_contacts()
                {
                    continue;
                }
                let addressed = id.and_then(|id| canvases.iter().position(|c| c.window.id == id));
                // A release may carry a different window ID or no window at all.
                let target = if matches!(ty, SDL_EVENT_FINGER_UP | SDL_EVENT_FINGER_CANCELED) {
                    touch::key_from_event(&event)
                        .and_then(|key| {
                            app.touch_page(key)
                                .and_then(|output| {
                                    canvases.iter().position(|c| c.output == Some(output))
                                })
                                .or_else(|| {
                                    canvases
                                        .iter()
                                        .position(|canvas| canvas.has_text_touch(key))
                                })
                        })
                        .or(addressed)
                } else {
                    addressed
                };
                let drawing = !app.picking
                    && !was_picking
                    && !toolbar_hidden
                    && !app.suspended
                    && !file_dialog.pending();
                if drawing
                    && ty == SDL_EVENT_PEN_BUTTON_DOWN
                    && !app.pass
                    && pen_button_event(&event).is_some_and(|button| {
                        app.pen_double
                            .pressed(button.which.0, button.button, button.timestamp)
                    })
                    && app.switch_pen_eraser()
                {
                    mode_changed = true;
                    toolbar_dirty = true;
                    for canvas in &mut canvases {
                        canvas.invalidate(DirtyReason::Content);
                    }
                    continue;
                }
                if !file_dialog.pending() && ty != SDL_EVENT_MOUSE_MOTION {
                    gui.event(&event, toolbar.id, toolbar.size());
                }
                if id == Some(toolbar.id)
                    && ty == SDL_EVENT_WINDOW_FOCUS_LOST
                    && !toolbar.input_focused()
                {
                    gui.sync_text_input(&toolbar, false);
                }
                if ty == SDL_EVENT_WINDOW_FOCUS_LOST {
                    app.pen_double.clear();
                }
                if let Some(pen @ PenEvent::Proximity(left)) =
                    pen.filter(|_| ty == SDL_EVENT_PEN_PROXIMITY_OUT)
                {
                    // A pen can leave proximity over a different window from the
                    // one that received its earlier packets.
                    app.for_each_page(|page| page.track_pen(pen));
                    for canvas in &mut canvases {
                        app.on_page(canvas.output, |page| {
                            canvas.cancel_text_pen(page, left.which)
                        });
                        canvas.invalidate(DirtyReason::Overlay);
                    }
                    toolbar_dirty = true;
                } else if let Some(index) =
                    target.or((ty == SDL_EVENT_FINGER_CANCELED && !app.multi).then_some(active))
                {
                    let canvas = &canvases[index];
                    let activates = drawing
                        && canvas.visible
                        && ((ty == SDL_EVENT_MOUSE_BUTTON_DOWN
                            && mouse_button_event(&event).is_some_and(|button| {
                                button.which != SDL_TOUCH_MOUSEID && button.which != SDL_PEN_MOUSEID
                            }))
                            || matches!(
                                ty,
                                SDL_EVENT_PEN_DOWN | SDL_EVENT_FINGER_DOWN | SDL_EVENT_KEY_DOWN
                            ))
                        && canvas.on_output(options.smoke);
                    if activates
                        && app.multi
                        && let Some(output) = canvas.output
                        && app.pages.active != Some(output)
                    {
                        canvases[active].flush_text_events(&mut app, gui.ctx.theme())?;
                        app.select_page(output);
                        canvases[active].suspend_text_input();
                        canvases[active].invalidate(DirtyReason::Content);
                        toolbar_dirty = true;
                    }
                    let canvas = &mut canvases[index];
                    if activates {
                        canvas.keep_toolbar_above(&toolbar);
                    }
                    let before = app.history_buttons();
                    let selection_before = app.input.text.selected;
                    let panel_before = app.panel;
                    let edited = app.on_page(canvas.output, |app| {
                        let had_contacts = app.input.has_contacts();
                        if drawing && canvas.visible && canvas.on_output(options.smoke) {
                            canvas.set_page_geometry(app);
                            if let Some(pen) = pen {
                                app.pen_event(pen, canvas.window.id);
                            } else {
                                app.event(&event, canvas.window.id, canvas.window.size());
                            }
                            if app.tool.is_text() && !app.pass {
                                let was_editing = app.input.text.editing();
                                let edited = canvas.text_event(app, &event);
                                if !was_editing && app.input.text.editing() {
                                    canvas.keep_toolbar_above(&toolbar);
                                }
                                return edited || had_contacts || app.input.has_contacts();
                            }
                        } else if let Some(pen) = pen {
                            app.track_pen(pen);
                        }
                        had_contacts || app.input.has_contacts()
                    });
                    canvas.invalidate_if(edited, DirtyReason::Overlay);
                    toolbar_dirty |= before != app.history_buttons();
                    toolbar_dirty |= selection_before != app.input.text.selected;
                    toolbar_dirty |= panel_before != app.panel;
                    toolbar_dirty |= app.panel.is_some() && (edited || activates);
                } else if let Some(pen) = pen {
                    // Pen events on the controller still drive palm rejection.
                    let index = if id == Some(toolbar.id) && app.multi {
                        canvas::active_index(&canvases, toolbar.display_id())
                    } else {
                        active
                    };
                    let canvas = &mut canvases[index];
                    let edited = app.on_page(canvas.output, |page| {
                        let had_touches = !page.input.touches.is_empty();
                        page.track_pen(pen);
                        let canceled_text = !page.input.pen_proximity.is_empty()
                            && canvas.cancel_text_touches(page);
                        canceled_text || (had_touches && page.input.touches.is_empty())
                    });
                    canvas.invalidate_if(edited, DirtyReason::Overlay);
                }
                toolbar_dirty |= app.panel == Some(crate::toolbar::Panel::Brush)
                    && matches!(ty, SDL_EVENT_PEN_AXIS | SDL_EVENT_PEN_PROXIMITY_OUT);
                if ty == SDL_EVENT_KEY_DOWN
                    && drawing
                    && (id == Some(toolbar.id)
                        || target.is_some_and(|index| {
                            canvases[index].visible && canvases[index].on_output(options.smoke)
                        }))
                {
                    toolbar_dirty = true;
                    for canvas in &mut canvases {
                        canvas.invalidate(DirtyReason::Content);
                    }
                    let was_editing = app.input.text.editing();
                    let from_toolbar = id == Some(toolbar.id);
                    let toolbar_claims_keys =
                        from_toolbar
                            && (toolbar_text_input
                                || egui::Popup::is_any_open(&gui.ctx)
                                || gui.raw.events.iter().any(|event| {
                                    matches!(event, egui::Event::PointerButton { .. })
                                }));
                    let key = key_event(&event).ok_or("SDL keyboard event has no keyboard data")?;
                    if from_toolbar
                        && was_editing
                        && !toolbar_claims_keys
                        && !key.repeat
                        && (key.key == SDLK_ESCAPE
                            || (matches!(key.key, SDLK_RETURN | SDLK_KP_ENTER)
                                && gui::modifiers(key.r#mod).command))
                    {
                        canvases[active].finish_text_editor(&mut app, gui.ctx.theme())?;
                        continue;
                    }
                    let command = app.keyboard(
                        &event,
                        toolbar_claims_keys || from_toolbar && gui.ctx.egui_wants_keyboard_input(),
                    );
                    if !was_editing && app.input.text.editing() {
                        let index = canvas::active_index(&canvases, app.pages.active);
                        let canvas = &mut canvases[index];
                        canvas.activate_text_editor();
                        canvas.keep_toolbar_above(&toolbar);
                    }
                    mode_changed |= command.mode;
                    if command.quit {
                        running = false;
                        break;
                    }
                }
                if let Some(PenEvent::Tip(tip)) = pen
                    && !tip.down
                {
                    // If SDL routed the release elsewhere, redraw the canvas
                    // that owned the pen so it drops the old live stroke.
                    for (index, canvas) in canvases.iter_mut().enumerate() {
                        if Some(index) == target {
                            continue;
                        }
                        let released = app.on_page(canvas.output, |page| {
                            let released = page.release_pen(tip.which.0);
                            let canceled_text = canvas.cancel_text_pen(page, tip.which);
                            released || canceled_text
                        });
                        canvas.invalidate_if(released, DirtyReason::Overlay);
                        toolbar_dirty |= released;
                    }
                }
            }
            if toolbar_color_changed {
                toolbar_color.refresh(&toolbar, toolbar_render.extended);
            }
            #[cfg(target_os = "macos")]
            if let Some(monitor) = &pencil_mode {
                let taps = monitor.take();
                // AppKit callbacks do not mutate App inside the Cocoa pump.
                // Apply gestures only after SDL's event batch, outside modal
                // pickers and native dialogs.
                if taps > 0
                    && !file_dialog.pending()
                    && !picker.active()
                    && !toolbar_hidden
                    && !app.suspended
                    && !app.picking
                    && !app.screenshot.active()
                {
                    for _ in 0..taps.min(16) {
                        if app.switch_pen_eraser() {
                            mode_changed = true;
                            toolbar_dirty = true;
                        }
                    }
                    if mode_changed {
                        for canvas in &mut canvases {
                            canvas.invalidate(DirtyReason::Content);
                        }
                    }
                }
            }
            if app.screenshot.active()
                && app.screenshot.recover_mouse_drag(mouse_released())
                && let Some(canvas) = canvases
                    .iter_mut()
                    .find(|canvas| app.screenshot.targets(canvas.window.id))
            {
                canvas.invalidate(DirtyReason::Overlay);
            }
            if !running {
                let active = canvas::active_index(&canvases, app.pages.active);
                canvases[active].flush_text_events(&mut app, gui.ctx.theme())?;
                return Ok(());
            }

            let pace_hover = !options.smoke
                && pacer.period < HOVER_FRAME_PERIOD
                && only_mouse_motion
                && !mode_changed
                && !topology_dirty
                && !app.wait_for_mouse_up
                && !picker.active()
                && !app.screenshot.active()
                && !file_dialog.pending()
                && !app.has_contacts()
                && !canvases
                    .iter()
                    .any(|canvas| canvas.animating() || canvas.background.pending());
            if pace_hover
                && let Some(deadline) = next_hover_frame
                && let Some(delay) = deadline.checked_duration_since(Instant::now())
                && !delay.is_zero()
            {
                // Do not sleep through input. SDL leaves the events queued;
                // clicks, typing and pen/touch bypass this deadline.
                if let Some(monitor) = &mut performance {
                    monitor.counts.event_waits += 1;
                    monitor.report();
                }
                event_ready = wait_for_events(&mut event, delay);
                return Ok(());
            }
            next_hover_frame = None;

            if let Some((kind, result)) = file_dialog.poll() {
                toolbar_dirty = true;
                restore_toolbar_focus = !app.screenshot.active();
                match kind {
                    DialogKind::ScreenshotFolder => match result {
                        Ok(Some(path)) => {
                            let previous = app.preferences.screenshot_folder.replace(path);
                            if let Err(error) = app.preferences.save(&preferences_path) {
                                app.preferences.screenshot_folder = previous;
                                app.status = text("Settings save failed").detail(error);
                            }
                        }
                        Ok(None) => (),
                        Err(error) => {
                            app.status = text("Could not choose a screenshot folder").detail(error);
                        }
                    },
                    DialogKind::ScreenshotFile => {
                        app.screenshot.close_save_as();
                        if let Some(canvas) = canvases
                            .iter_mut()
                            .find(|canvas| app.screenshot.targets(canvas.window.id))
                        {
                            canvas.invalidate(DirtyReason::Overlay);
                            canvas.suspend_text_input();
                            match result {
                                Ok(Some(path)) => {
                                    if let Err(error) = app.screenshot.save(Destination::File(path))
                                    {
                                        app.screenshot.show_error(error);
                                    }
                                }
                                Ok(None) => (),
                                Err(error) => app.screenshot.show_error(error),
                            }
                            if canvas.visible {
                                canvas.window.focus_keyboard();
                            }
                        }
                    }
                }
            }

            if !options.smoke && video == "x11" && last_displays.elapsed() >= X11_DISPLAY_POLL {
                topology_dirty |= topology.poll_x11();
                last_displays = Instant::now();
            }
            if !options.smoke && topology_dirty {
                let moved_to = if follow_controller && controller_moved {
                    let reported = toolbar.display_id();
                    (std::mem::replace(&mut controller_display, reported) != reported)
                        .then_some(reported)
                        .flatten()
                } else {
                    None
                };
                let requested = requested_display.take();
                let displays = match topology.connected() {
                    Ok(mut displays) => {
                        displays.retain(|display| !disconnected.contains(&display.id));
                        Cow::Owned(displays)
                    }
                    Err(error) => {
                        app.status = text("Display query failed").detail(error);
                        toolbar_dirty = true;
                        if app
                            .displays
                            .iter()
                            .any(|display| disconnected.contains(&display.id))
                        {
                            Cow::Owned(
                                app.displays
                                    .iter()
                                    .filter(|display| !disconnected.contains(&display.id))
                                    .cloned()
                                    .collect(),
                            )
                        } else {
                            Cow::Borrowed(app.displays.as_slice())
                        }
                    }
                };
                let was_suspended = app.suspended;
                let reported = canvases[0]
                    .window
                    .display_id()
                    .filter(|id| displays.iter().any(|display| display.id == *id));
                let desired = requested.or(moved_to);
                let target = if wayland {
                    reported.or(desired)
                } else {
                    desired
                };
                let topology_changed = displays.as_ref() != app.displays;
                if topology_changed {
                    connected = displays.iter().map(|display| display.id).collect();
                }
                let previous_page = app.pages.active;
                let switch_page = target.is_some_and(|id| Some(id) != previous_page);
                let flush_text = switch_page
                    && displays
                        .iter()
                        .any(|display| Some(display.id) == previous_page);
                let displays = (topology_changed || switch_page).then(|| displays.into_owned());
                if flush_text {
                    let active = canvas::active_index(&canvases, previous_page);
                    canvases[active].flush_text_events(&mut app, gui.ctx.theme())?;
                }
                let (layout, removed) = if let Some(displays) = displays {
                    toolbar_dirty = true;
                    app.refresh_displays(displays, target)
                } else {
                    (false, false)
                };
                if app.multi
                    && previous_page != app.pages.active
                    && let Some(canvas) = canvases
                        .iter_mut()
                        .find(|canvas| canvas.output == previous_page)
                {
                    canvas.suspend_text_input();
                    canvas.invalidate(DirtyReason::Overlay);
                }
                if requested.is_some()
                    && !wayland
                    && let Err(error) = toolbar.arrange_toolbar(toolbar_expanded, app.pages.active)
                {
                    app.status = text("Toolbar layout failed").detail(error);
                }
                if (was_suspended || removed)
                    && let Some(id) = app.pages.active
                {
                    let _ = toolbar.recover_on_display(id);
                }
                if topology_changed || layout || topology_dirty {
                    if (layout || removed) && picker.active() {
                        picker.cancel();
                    }
                    if (layout || removed || topology_changed) && app.screenshot.active() {
                        app.screenshot.abandon();
                        restore_toolbar_focus = true;
                        mode_changed = true;
                    }
                    if let Err(error) =
                        canvas::reconcile(&mut canvases, &mut app, &toolbar, &options, &runtime)
                    {
                        app.status = canvas::failure(error);
                        toolbar_dirty = true;
                    }
                }
                if wayland && requested.is_some_and(|id| Some(id) != reported) {
                    app.status =
                        text("The Wayland compositor controls window order and placement.").into();
                    toolbar_dirty = true;
                }
                if removed
                    && app.preferences.restores_session()
                    && app.pages.needs_save(&app.history)
                    && let Err(error) = app.save_session()
                {
                    app.status = text("Save after display removal failed").detail(error);
                    toolbar_dirty = true;
                }
                topology_dirty = false;
            }

            let active = canvas::active_index(&canvases, app.pages.active);
            pacer.configure(app.frame_rate, app.refresh_hz(), Instant::now());
            for canvas in &mut canvases {
                if !canvas.background.frozen {
                    continue;
                }
                let mode = canvas.snapshot_mode(video, xwayland, options.sdr);
                if let Err(reason) = canvas.update_background(
                    &app.displays,
                    &connected,
                    mode,
                    !app.pass && !app.hidden && !picker.active() && !app.screenshot.active(),
                ) {
                    app.status = reason.into();
                    canvas.invalidate(DirtyReason::Overlay);
                    toolbar_dirty = true;
                }
            }
            if let Some(index) = canvases
                .iter()
                .position(|canvas| app.screenshot.targets(canvas.window.id))
            {
                let canvas = &mut canvases[index];
                if let Some(result) =
                    app.screenshot
                        .poll_capture(&canvas.window, &app.displays, wayland || xwayland)
                {
                    canvas.invalidate(DirtyReason::Overlay);
                    match result {
                        Ok(true) => canvas.window.focus_keyboard(),
                        Ok(false) => {
                            toolbar_dirty = true;
                            restore_toolbar_focus = true;
                            mode_changed = true;
                        }
                        Err(error) => {
                            app.panel = Some(crate::toolbar::Panel::Settings);
                            app.status = text("Screenshot failed").detail(error);
                            toolbar_dirty = true;
                            restore_toolbar_focus = true;
                            mode_changed = true;
                        }
                    }
                }
            }
            let mut open_save_as = false;
            if let Some((direct, result)) = app.screenshot.poll_save() {
                if let Some(canvas) = canvases
                    .iter_mut()
                    .find(|canvas| app.screenshot.targets(canvas.window.id))
                {
                    canvas.invalidate(DirtyReason::Overlay);
                    if result.is_ok() {
                        canvas.suspend_text_input();
                    }
                }
                match result {
                    Ok(path) => {
                        app.screenshot.cancel();
                        app.status = text("Screenshot saved").detail(path.display());
                        toolbar_dirty = true;
                        restore_toolbar_focus = true;
                        mode_changed = true;
                    }
                    Err(SaveError::Exists(path)) if app.screenshot.ready() => {
                        app.screenshot.confirm_replace(path);
                    }
                    Err(SaveError::Exists(path)) => {
                        app.status = text("Screenshot not saved; file already exists")
                            .detail(path.display());
                        toolbar_dirty = true;
                    }
                    Err(SaveError::Cancelled) => {
                        app.screenshot.cancel();
                        toolbar_dirty = true;
                        restore_toolbar_focus = true;
                        mode_changed = true;
                    }
                    Err(SaveError::Failed(error)) if app.screenshot.ready() => {
                        app.screenshot.show_error(error);
                        open_save_as = direct;
                    }
                    Err(SaveError::Failed(error)) => {
                        app.status = text("Screenshot save failed").detail(error);
                        toolbar_dirty = true;
                    }
                }
            }
            let hide = picker.hides_windows()
                || canvases.iter().any(|c| c.background.pending())
                || app.screenshot.portal_fallback_requested();
            toolbar_dirty |= capture_visibility(
                &mut canvases,
                &toolbar,
                &mut tooltips,
                &mut toolbar_hidden,
                hide,
                app.screenshot.active(),
            )?;
            app.screenshot.acknowledge_portal_fallback_hidden();
            let mut restore_text_focus = false;
            let pick_display = canvases[active]
                .output
                .and_then(|id| app.displays.iter().find(|display| display.id == id));
            if let Some(result) = picker.poll(&canvases[active].window, pick_display, &app.displays)
            {
                app.picking = false;
                let origin = text_pick.take();
                let canvas = &canvases[active];
                let on_text = origin.as_ref().is_some_and(|(window, output, target)| {
                    *window == canvas.window.id
                        && *output == canvas.output
                        && app.matches_text_pick_target(target)
                });
                if on_text {
                    app.input.text.refocus();
                    restore_text_focus = app.input.text.editing();
                }
                let result = if origin.is_some() && !on_text {
                    Ok(None)
                } else {
                    result
                };
                toolbar_dirty = true;
                for canvas in &mut canvases {
                    canvas.invalidate(DirtyReason::Surface);
                    canvas.guard_dirty = true;
                }
                app.status = match result {
                    Ok(Some(color)) => {
                        let applied = if on_text {
                            app.pick_text_color(color)
                        } else {
                            let color = color.converted(app.color.space);
                            app.select_color(color);
                            Some(color)
                        };
                        if let Some(color) = applied {
                            text("Picked").detail(color.hex())
                        } else {
                            text("Color selection cancelled").into()
                        }
                    }
                    Ok(None) => text("Color selection cancelled").into(),
                    Err(error) => text("Screen color picker failed").detail(error),
                };
            }
            for canvas in &mut canvases {
                if let Some(result) = canvas.background.poll(&canvas.window) {
                    canvas.invalidate(DirtyReason::Content);
                    toolbar_dirty = true;
                    app.status = match result {
                        Ok(()) => {
                            text("Desktop frozen. Select Live desktop to resume the background.")
                                .into()
                        }
                        Err(error) => text("Showing the live desktop").detail(error),
                    };
                }
            }
            let hide = picker.hides_windows()
                || canvases.iter().any(|c| c.background.pending())
                || app.screenshot.portal_fallback_requested();
            toolbar_dirty |= capture_visibility(
                &mut canvases,
                &toolbar,
                &mut tooltips,
                &mut toolbar_hidden,
                hide,
                app.screenshot.active(),
            )?;
            app.screenshot.acknowledge_portal_fallback_hidden();
            if hide {
                event_ready = wait_for_events(&mut event, Duration::from_millis(8));
                return Ok(());
            }

            let expanded = (app.panel.is_some() || app.panel_retiring.is_some()) && !app.picking;
            if expanded != toolbar_expanded || controller_scale_changed {
                toolbar_dirty = true;
                controller_bounds_changed = true;
                toolbar_expanded = expanded;
                if let Err(error) = toolbar.arrange_toolbar(expanded, None) {
                    app.status = text("Toolbar layout failed").detail(error);
                }
            }
            let theme = appearance.theme(app.preferences.theme);
            if gui.ctx.theme() != theme {
                gui.ctx.set_theme(theme);
                toolbar_dirty = true;
                for canvas in &mut canvases {
                    canvas.invalidate(DirtyReason::Content);
                }
            }
            #[cfg(target_os = "linux")]
            let previous_wayland = app.preferences.wayland;
            let mut previous_preferences = None;
            let was_board = app.board;
            app.frozen = canvases[active].background.frozen;
            let mut cmd = Commands::default();
            let mut output = None;
            if !toolbar_hidden
                && (toolbar_dirty
                    || !gui.raw.events.is_empty()
                    || toolbar_repaint_at.is_some_and(|at| Instant::now() >= at))
            {
                let panel = app.panel.filter(|_| !app.picking).or(app.panel_retiring);
                if panel == Some(crate::toolbar::Panel::Settings) {
                    previous_preferences = Some(app.preferences.panel_values());
                }
                toolbar_dirty = false;
                if app.input.text.editing()
                    && (toolbar.input_focused()
                        || gui
                            .raw
                            .events
                            .iter()
                            .any(|event| matches!(event, egui::Event::PointerButton { .. })))
                {
                    canvases[active].flush_text_events(&mut app, theme)?;
                }
                let mut input = gui.input(&toolbar);
                input.predicted_dt = pacer.period.as_secs_f32();
                let canvas = &canvases[active];
                let ui_started = performance.as_ref().map(|_| Instant::now());
                crate::toolbar::clear_hover(&gui.ctx);
                let frame = gui.ctx.run_ui(input, |ui| {
                    cmd = app.ui(
                        ui,
                        canvas,
                        video,
                        || {
                            canvas
                                .snapshot_mode(video, xwayland, options.sdr)
                                .unavailable()
                        },
                        mark.id(),
                        file_dialog.pending(),
                    )
                });
                if let (Some(start), Some(monitor)) = (ui_started, &mut performance) {
                    monitor.counts.toolbar_ui_time += start.elapsed();
                }
                toolbar_text_input = frame.platform_output.ime.is_some();
                toolbar_repaint_at = gui::repaint_at(&frame);
                output = Some(frame);
            }
            if cmd.quit {
                running = false;
                return Ok(());
            }
            mode_changed |= cmd.mode;
            if cmd.screenshot_folder && !file_dialog.pending() {
                app.finish_all_contacts();
                tooltips.clear();
                for canvas in &mut canvases {
                    canvas.show(&toolbar, false)?;
                }
                gui.suspend_input(&toolbar);
                let location = screenshot::default_folder(&app.preferences);
                file_dialog.open(DialogKind::ScreenshotFolder, location.as_deref());
                cmd.redraw_canvas = true;
                toolbar_dirty = true;
            }
            if cmd.screenshot
                && !file_dialog.pending()
                && !picker.active()
                && !app.screenshot.saving()
            {
                let canvas = &mut canvases[active];
                canvas.finish_text_editor(&mut app, theme)?;
                app.finish_all_contacts();
                gui.suspend_input(&toolbar);
                gui.clear_events();
                app.screenshot
                    .start(&canvas.window, app.preferences.screenshot_hdr);
                mode_changed = true;
                cmd.redraw_canvas = true;
            }
            if let Some(index) = cmd.font_selection
                && let Some(catalog) = app.font_catalog.take()
            {
                if let Some(font) = catalog.get(index) {
                    app.finish_all_contacts();
                    cmd.redraw_canvas |=
                        app.install_annotation_font(&font.path, &annotation_font_path);
                    toolbar_dirty = true;
                }
                app.font_catalog = Some(catalog);
            }
            if let Some((from, to)) = cmd.font_reorder {
                match app.text_fonts.move_font(from, to, &annotation_font_path) {
                    Ok(()) => cmd.redraw_canvas = true,
                    Err(error) => {
                        app.status = text("Could not reorder fonts").detail(error);
                    }
                }
                toolbar_dirty = true;
            }
            if let Some(id) = cmd.font_remove.take() {
                match app.text_fonts.remove_font(&id, &annotation_font_path) {
                    Ok(()) => cmd.redraw_canvas = true,
                    Err(error) => {
                        app.status = text("Could not remove font").detail(error);
                    }
                }
                toolbar_dirty = true;
            }
            if cmd.reset_font {
                match app.text_fonts.reset(&annotation_font_path) {
                    Ok(()) => {
                        app.status = text("Using the included annotation font").into();
                        cmd.redraw_canvas = true;
                    }
                    Err(error) => {
                        app.status = text("Could not reset the annotation font").detail(error)
                    }
                }
                toolbar_dirty = true;
            }
            #[cfg(target_os = "linux")]
            let relogin = app.update_gnome_guide(&mut cmd, previous_wayland, options.smoke);
            if cmd.preferences {
                toolbar_dirty = true;
                if let Some(previous_preferences) = previous_preferences
                    && (cmd.reset_screenshot_folder
                        || app.preferences.panel_values() != previous_preferences)
                {
                    topology_dirty |= update_preferences(
                        &mut app,
                        &preferences_path,
                        previous_preferences,
                        cmd.reset_screenshot_folder,
                        !wayland && !options.smoke,
                    );
                }
                #[cfg(target_os = "linux")]
                if relogin && app.preferences.wayland {
                    app.status = crate::gnome::relogin_status();
                }
            }
            if cmd.background {
                if picker.active() {
                    picker.cancel();
                }
                app.finish_all_contacts();
                if app.board.is_some() {
                    for canvas in &mut canvases {
                        canvas.background.live();
                    }
                } else {
                    let background = &mut canvases[active].background;
                    if app.frozen {
                        background.freeze();
                        if app.pass || app.hidden {
                            background.pause_capture();
                        }
                    } else {
                        background.live();
                    }
                }
            }
            if cmd.pick && !app.screenshot.active() && !file_dialog.pending() {
                // Toolbar picks are brush picks, not delayed text-target results.
                text_pick = None;
                if picker.active() {
                    picker.cancel();
                } else {
                    if app.tool.is_text() && !app.pass {
                        app.for_each_page(App::stop);
                    } else {
                        app.finish_all_contacts();
                    }
                    app.picking = true;
                    picker.start(wayland || xwayland);
                }
            }
            if let Some(id) = cmd.display {
                requested_display = Some(id);
                topology_dirty = true;
            }
            if cmd.frame_rate {
                if let Err(error) = app.frame_rate.save(&state_dir().join("frame-rate.json")) {
                    app.status = text("Frame-rate setting save failed").detail(error);
                }
                pacer.configure(app.frame_rate, app.refresh_hz(), Instant::now());
            }
            let redraw = cmd.redraw_canvas
                || mode_changed
                || cmd.background
                || cmd.pick
                || was_board != app.board;
            for canvas in &mut canvases {
                canvas.invalidate_if(redraw, DirtyReason::Overlay);
                canvas.guard_dirty |= controller_bounds_changed || mode_changed || cmd.pick;
            }

            let screenshot_active = app.screenshot.active();
            let hide = picker.hides_windows()
                || canvases.iter().any(|c| c.background.pending())
                || app.screenshot.portal_fallback_requested();
            toolbar_dirty |= capture_visibility(
                &mut canvases,
                &toolbar,
                &mut tooltips,
                &mut toolbar_hidden,
                hide,
                screenshot_active,
            )?;
            app.screenshot.acknowledge_portal_fallback_hidden();
            if toolbar_hidden && let Some(mut output) = output.take() {
                output.shapes.clear();
                output.platform_output.ime = None;
                gui.paint(&toolbar_render, &toolbar, &toolbar_color, output)?;
            }
            if hide {
                event_ready = wait_for_events(&mut event, Duration::from_millis(8));
                return Ok(());
            }
            if app.input.text.editing() && !app.picking && !restore_text_focus {
                let toolbar_focused = toolbar.input_focused();
                if toolbar_focused {
                    app.input.text.saw_input_focus();
                }
                let canvas = &mut canvases[active];
                let busy = toolbar_focused
                    && (controller_moved
                        || !mouse_released()
                        || gui.ctx.input(|input| input.pointer.any_down())
                        || egui::Popup::is_any_open(&gui.ctx));
                // A separately hosted on-screen keyboard may own the OS
                // focus while still typing into this canvas. The ordinary
                // toolbar-to-canvas 150ms timeout must not finish its editor.
                // An actual toolbar text field still takes precedence.
                if app.input.text.screen_keyboard_session() && !toolbar_text_input {
                    text_focus.deadline = None;
                } else {
                    match text_focus.update(
                        Instant::now(),
                        canvas.window.input_focused(),
                        toolbar_focused,
                        toolbar_text_input,
                        busy,
                    ) {
                        text::FocusAction::Keep => (),
                        text::FocusAction::ReturnToCanvas => {
                            gui.sync_text_input(&toolbar, false);
                            canvas.focus_text_editor();
                            canvas.keep_toolbar_above(&toolbar);
                        }
                        text::FocusAction::Finish => {
                            canvas.finish_text_editor(&mut app, theme)?;
                            toolbar_dirty = true;
                        }
                    }
                }
            } else {
                text_focus.deadline = None;
            }
            // Stop the canvas editor before enabling the toolbar's IME.
            let toolbar_ime_active = toolbar_text_input
                && !toolbar_hidden
                && toolbar.input_focused()
                && !file_dialog.pending();
            gui.sync_text_input(&toolbar, toolbar_ime_active);
            let mut presented = false;
            if let Some(mut output) = output {
                let toolbar_started = performance.as_ref().map(|_| Instant::now());
                presented = true;
                if !toolbar_ime_active {
                    output.platform_output.ime = None;
                }
                let rebuilt = toolbar.update_rounded_shape(&mut toolbar_shape_size);
                if let (Some(start), Some(monitor)) = (toolbar_started, &mut performance) {
                    monitor.counts.toolbar_shape_time += start.elapsed();
                    monitor.counts.toolbar_shape_updates += u64::from(matches!(rebuilt, Ok(true)));
                }
                if let Err(error) = rebuilt {
                    // Some compositors lack native shape masks. Keep a visible
                    // rounded, alpha-composited UI rather than terminating the
                    // entire application; retry after a real size/DPI change.
                    eprintln!("OverInk: native toolbar shape unavailable: {error}");
                }
                toolbar_render.begin(&toolbar, [0.; 4])?;
                gui.paint(&toolbar_render, &toolbar, &toolbar_color, output)?;
                let swap_started = performance.as_ref().map(|_| Instant::now());
                toolbar_render.present()?;
                #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                if std::mem::take(&mut place_kwin_toolbar) {
                    // The first buffer maps the native Wayland toplevel.
                    crate::kwin::place_toolbar();
                }
                if let Some(monitor) = &mut performance {
                    monitor.counts.toolbar_frames += 1;
                    if let Some(start) = toolbar_started {
                        monitor.counts.toolbar_present_time += start.elapsed();
                    }
                    if let Some(start) = swap_started {
                        monitor.counts.toolbar_swap_time += start.elapsed();
                    }
                }
                tooltips.update(&toolbar, &gui, app.language, &toolbar_color);
            }
            if !follow_controller {
                toolbar.sync_and_pump_events();
                controller_display = toolbar.display_id();
                follow_controller = true;
            }
            let keep_editor_open = restore_text_focus
                || toolbar.input_focused()
                || text_focus.deadline.is_some()
                || app.input.text.screen_keyboard_session();
            let mouse = !picker.choosing() && app.mouse_ready();
            let mut unsafe_layer = false;
            #[cfg(target_os = "windows")]
            let refresh_stack = !options.smoke
                && !file_dialog.pending()
                && (overlay_order_lost || mode_changed || controller_bounds_changed);
            let mut extended_ink_bytes: usize = canvases
                .iter()
                .map(canvas::Canvas::extended_ink_bytes)
                .sum();
            for (index, canvas) in canvases.iter_mut().enumerate() {
                extended_ink_bytes -= canvas.extended_ink_bytes();
                let screenshot = app.screenshot.targets(canvas.window.id);
                let mouse = mouse && !screenshot;
                // The native chooser owns interaction while pending. Even a
                // screenshot canvas kept as a Wayland transient parent would
                // remain fullscreen and always-on-top behind the chooser.
                let visible = if file_dialog.pending() || picker.hides_windows() {
                    // Native macOS and Wayland portal samplers must see the
                    // desktop beneath OverInk, not its transparent ink canvas.
                    // Keep only the movable Cancel/Quit controller visible.
                    false
                } else {
                    screenshot
                        || (options.smoke
                            || !app.hidden
                                && !app.suspended
                                && canvas.output.is_some_and(|id| connected.contains(&id)))
                            && (app.multi || index == active)
                            && (!picker.choosing() || index == active)
                };
                let raise_for_screenshot =
                    visible && screenshot && (cmd.screenshot || !canvas.visible);
                canvas.show(&toolbar, visible)?;
                if raise_for_screenshot {
                    canvas.window.focus_keyboard();
                }
                if visible {
                    if index == active && restore_text_focus && app.input.text.editing() {
                        gui.sync_text_input(&toolbar, false);
                        canvas.focus_text_editor();
                        canvas.keep_toolbar_above(&toolbar);
                        text_focus.deadline = Some(Instant::now() + Duration::from_millis(150));
                    }
                    if let Err(error) = canvas.update_guard(&toolbar, mouse) {
                        app.status = canvas::failure(error);
                        unsafe_layer = true;
                        break;
                    }
                    #[cfg(target_os = "windows")]
                    if !options.smoke {
                        // Restore the interactive frame before D3D presents.
                        if let Err(error) = canvas.apply_input(mouse) {
                            app.status = canvas::failure(error);
                            unsafe_layer = true;
                            break;
                        }
                        if refresh_stack {
                            canvas.window.raise();
                            canvas.invalidate_if(overlay_order_lost, DirtyReason::Overlay);
                        }
                    }
                    let frozen = canvas.background.frozen;
                    let history_before = app.history_buttons();
                    let selection_before = app.input.text.selected;
                    let canvas_started = performance.as_ref().map(|_| Instant::now());
                    let mut breakdown = canvas::CanvasPaintTimings::default();
                    let painted = canvas.paint(
                        &mut app,
                        &options,
                        canvas::PaintFlags {
                            picker_choosing: picker.choosing(),
                            keep_editor_open,
                        },
                        theme,
                        ink::MAX_EXTENDED_INK_TEXTURE_BYTES.saturating_sub(extended_ink_bytes),
                        performance.as_ref().map(|_| &mut breakdown),
                    )?;
                    presented |= painted;
                    if painted && let Some(monitor) = &mut performance {
                        monitor.counts.canvas_frames += 1;
                        if let Some(start) = canvas_started {
                            let elapsed = start.elapsed();
                            monitor.counts.canvas_present_time += elapsed;
                            if index == active && app.input.text.osk_visible() {
                                monitor.counts.keyboard_canvas_frames += 1;
                                monitor.counts.keyboard_canvas_time += elapsed;
                            }
                        }
                        monitor.counts.canvas_ink_time += breakdown.ink;
                        monitor.counts.canvas_text_ui_time += breakdown.text_ui;
                        monitor.counts.canvas_text_geometry_time += breakdown.text_geometry;
                        monitor.counts.canvas_static_text_time += breakdown.static_text;
                        monitor.counts.canvas_swap_time += breakdown.present;
                    }
                    if screenshot && painted {
                        app.screenshot.presented();
                    }
                    extended_ink_bytes += canvas.extended_ink_bytes();
                    toolbar_dirty |= frozen != canvas.background.frozen;
                    toolbar_dirty |= history_before != app.history_buttons();
                    toolbar_dirty |= selection_before != app.input.text.selected;
                    #[cfg(not(target_os = "windows"))]
                    if !options.smoke
                        && let Err(error) = canvas.apply_input(mouse)
                    {
                        app.status = canvas::failure(error);
                        unsafe_layer = true;
                        break;
                    }
                }
            }
            if unsafe_layer {
                restore_toolbar_focus |= app.screenshot.active();
                app.screenshot.abandon();
                app.hidden = true;
                toolbar_dirty = true;
                for canvas in &mut canvases {
                    canvas.show(&toolbar, false)?;
                }
            } else {
                #[cfg(target_os = "windows")]
                if refresh_stack && !toolbar_hidden {
                    // Raise the toolbar last, above all visible canvases.
                    toolbar.raise();
                }
                #[cfg(not(target_os = "windows"))]
                if mode_changed || controller_bounds_changed || picker.choosing() {
                    let toolbar_display = toolbar.display_id();
                    if let Some(canvas) = canvases.iter_mut().find(|canvas| {
                        canvas.visible && (wayland || canvas.output == toolbar_display)
                    }) {
                        canvas.keep_toolbar_above(&toolbar);
                    }
                }
            }
            // Only a direct-finger re-tap or the annotation keyboard button
            // requests the OSK. Mouse/pen focus still allows normal hardware
            // typing and IME composition without opening the keyboard.
            if app.input.text.take_keyboard_request()
                && !options.smoke
                && !app.picking
                && !app.screenshot.active()
                && !file_dialog.pending()
                && app.tool.is_text()
                && !app.pass
                && app.input.text.editing()
            {
                let canvas = &mut canvases[active];
                gui.sync_text_input(&toolbar, false);
                canvas.focus_text_editor();
                canvas.keep_toolbar_above(&toolbar);
                text_focus.deadline = None;
                if app.preferences.keyboard_source == KeyboardSource::System
                    && crate::keyboard::system_supported(video)
                {
                    // Respect an explicit Windows system-keyboard preference:
                    // never leave an old OverInk overlay open behind TabTip.
                    app.input.text.close_osk();
                    match crate::keyboard::show(&canvas.window, video) {
                        Ok(()) => app.input.text.mark_screen_keyboard_open(),
                        Err(error) => {
                            #[cfg(not(target_os = "windows"))]
                            app.input.text.open_osk();
                            // Windows already tried InputPane, TabTip and
                            // osk.exe. Report failure rather than silently
                            // substituting the keyboard the user opted out of.
                            #[cfg(target_os = "windows")]
                            let message = text("Windows system keyboard unavailable");
                            #[cfg(not(target_os = "windows"))]
                            let message = text("Using OverInk keyboard");
                            app.status = message.detail(error);
                        }
                    }
                } else {
                    // macOS and X11 have no reliable universal OSK request.
                    // This egui overlay cannot steal the native editor focus.
                    app.input.text.open_osk();
                }
                canvas.invalidate(DirtyReason::Overlay);
                toolbar_dirty = true;
            }
            if app.input.text.take_input_source_request() {
                if let Err(error) = crate::keyboard::switch_input_method() {
                    app.status = text("Could not switch input method").detail(error);
                }
                toolbar_dirty = true;
            }
            // Consume requests even when the picker cannot start, so an old
            // click does not unexpectedly launch a picker after switching modes.
            if app.input.text.take_screen_pick()
                && !app.picking
                && !app.screenshot.active()
                && !file_dialog.pending()
                && let Some(target) = app.text_pick_target()
            {
                app.input.text.refocus();
                let canvas = &mut canvases[active];
                canvas.suspend_text_input();
                text_pick = Some((canvas.window.id, canvas.output, target));
                app.picking = true;
                picker.start(wayland || xwayland);
                toolbar_dirty = true;
                for canvas in &mut canvases {
                    canvas.invalidate(DirtyReason::Surface);
                    canvas.guard_dirty = true;
                }
            }
            if let Some(action) = app.screenshot.action()
                && let Some(canvas) = canvases
                    .iter_mut()
                    .find(|canvas| app.screenshot.targets(canvas.window.id))
            {
                canvas.invalidate(DirtyReason::Overlay);
                match action {
                    MenuAction::Cancel => {
                        app.screenshot.cancel();
                        canvas.suspend_text_input();
                        toolbar_dirty = true;
                        restore_toolbar_focus = true;
                    }
                    MenuAction::SaveAs => open_save_as = true,
                    MenuAction::Replace => {
                        if let Err(error) = app.screenshot.replace_file() {
                            app.screenshot.show_error(error);
                        }
                    }
                    MenuAction::Save => {
                        let directory = screenshot::default_folder(&app.preferences);
                        if let Some(path) = directory {
                            if let Err(error) =
                                app.screenshot.save(Destination::Folder(path.into_owned()))
                            {
                                app.screenshot.show_error(error);
                                open_save_as = true;
                            }
                        } else {
                            open_save_as = true;
                        }
                    }
                }
            }
            if open_save_as
                && !file_dialog.pending()
                && canvases
                    .iter()
                    .any(|canvas| app.screenshot.targets(canvas.window.id))
            {
                // Hide the fullscreen selection *before* opening the native
                // chooser, even on Linux/FreeBSD. Wayland transient parents
                // cannot be hidden without also affecting a modal child, so
                // screenshot-save choosers are deliberately unparented.
                for canvas in &mut canvases {
                    canvas.show(&toolbar, false)?;
                }
                app.screenshot
                    .open_save_as(&mut file_dialog, &app.preferences);
            }
            if screenshot_active && !app.screenshot.active() {
                toolbar_dirty |= capture_visibility(
                    &mut canvases,
                    &toolbar,
                    &mut tooltips,
                    &mut toolbar_hidden,
                    hide,
                    false,
                )?;
            }
            if restore_toolbar_focus && !toolbar_hidden && !file_dialog.pending() {
                toolbar.raise();
                restore_toolbar_focus = false;
            }
            if !options.smoke
                && app.preferences.restores_session()
                && app.last_save.elapsed() >= AUTOSAVE_INTERVAL
                && !app.has_contacts()
            {
                if app.pages.needs_save(&app.history)
                    && let Err(error) = app.save_session()
                {
                    app.status = text("Autosave failed").detail(error);
                    toolbar_dirty = true;
                }
                app.last_save = Instant::now();
            }
            // Release adaptive ink caches even when no canvas needs another frame.
            let now = Instant::now();
            let cache_deadline = canvases
                .iter_mut()
                .filter_map(|canvas| canvas.trim_idle_gpu_cache(now))
                .min();
            frame += 1;
            if options.smoke && frame >= 3 {
                let path = state_dir();
                std::fs::create_dir_all(&path).map_err(|e| e.to_string())?;
                std::fs::write(
                    path.join("smoke.svg"),
                    export::svg(app.history.document(), &app.text_fonts)?,
                )
                .map_err(|e| e.to_string())?;
                for (name, render) in [
                    ("smoke.bmp", &canvases[active].render),
                    ("toolbar.bmp", &toolbar_render),
                ] {
                    render.save_bmp(&path.join(name))?;
                }
                println!(
                    "OverInk smoke OK: {} strokes, native pressure and multi-touch events, egui textures, SDL geometry, SVG, BMP",
                    app.history.strokes().len()
                );
                running = false;
            }
            if presented {
                let now = Instant::now();
                let delay = pacer.delay(now);
                if pace_hover && saw_passive_mouse_motion {
                    next_hover_frame = Some(iteration_started + HOVER_FRAME_PERIOD);
                } else {
                    // Active strokes use the configured rate. Cap UI
                    // animation and fading trails at 90 Hz.
                    let delay = if options.smoke || app.has_contacts() {
                        delay
                    } else {
                        let period = pacer.period.max(UI_FRAME_PERIOD);
                        delay.max((iteration_started + period).saturating_duration_since(now))
                    };
                    if let Some(monitor) = &mut performance {
                        monitor.counts.frame_sleeps += 1;
                    }
                    if !delay.is_zero() {
                        std::thread::sleep(delay);
                    }
                }
            } else if (!toolbar_dirty || toolbar_hidden) && !topology_dirty {
                let now = Instant::now();
                let mut timeout = if app.wait_for_mouse_up
                    || picker.active()
                    || file_dialog.needs_poll()
                    || app.screenshot.waiting()
                {
                    Duration::from_millis(8)
                } else if app.input.text.editing() && toolbar.input_focused() {
                    Duration::from_millis(24)
                } else {
                    IDLE_EVENT_WAIT
                };
                // SDL still wakes immediately on events. Keep the X11
                // topology and autosave deadlines without a generic 500 ms poll.
                if video == "x11" && !options.smoke {
                    timeout = timeout
                        .min(X11_DISPLAY_POLL.saturating_sub(now.duration_since(last_displays)));
                }
                if app.preferences.restores_session() && !options.smoke && !app.has_contacts() {
                    timeout = timeout
                        .min(AUTOSAVE_INTERVAL.saturating_sub(now.duration_since(app.last_save)));
                }
                if let Some(deadline) = text_focus.deadline {
                    timeout = timeout.min(deadline.saturating_duration_since(now));
                }
                if let Some(deadline) = cache_deadline {
                    timeout = timeout.min(deadline.saturating_duration_since(now));
                }
                if !toolbar_hidden && let Some(at) = toolbar_repaint_at {
                    timeout = timeout.min(at.saturating_duration_since(now));
                }
                for at in canvases
                    .iter()
                    .filter(|canvas| canvas.visible)
                    .filter_map(|canvas| canvas.text_repaint_at)
                {
                    timeout = timeout.min(at.saturating_duration_since(now));
                }
                if let Some(monitor) = &mut performance {
                    monitor.counts.event_waits += 1;
                }
                event_ready = wait_for_events(&mut event, timeout);
            }
            if let Some(monitor) = &mut performance {
                monitor.report();
            }
            Ok(())
        })?;
    }
    if !options.smoke {
        app.finish_session()?;
    }
    Ok(())
}

fn smoke_text_history(app: &mut App, canvas: &mut canvas::Canvas) -> Result<(), String> {
    app.use_tool(Tool::Text);
    let window_id = canvas.window.id;
    for (r#type, down) in [
        (SDL_EVENT_MOUSE_BUTTON_DOWN, true),
        (SDL_EVENT_MOUSE_BUTTON_UP, false),
    ] {
        canvas.text_event(
            app,
            &SDL_Event {
                button: SDL_MouseButtonEvent {
                    r#type,
                    windowID: window_id,
                    button: LEFT_BUTTON,
                    down,
                    x: 80.,
                    y: 70.,
                    ..Default::default()
                },
            },
        );
    }
    if !canvas.window.text_input_active() {
        return Err("Canvas text input smoke failed".into());
    }
    canvas.text_event(
        app,
        &SDL_Event {
            text: SDL_TextInputEvent {
                r#type: SDL_EVENT_TEXT_INPUT,
                windowID: window_id,
                text: c"Queued annotation".as_ptr(),
                ..Default::default()
            },
        },
    );
    canvas.flush_text_events(app, egui::Theme::Light)?;
    app.change_history(HistoryAction::Undo);
    if !app.history.text_boxes().is_empty() || app.history.can_undo() {
        return Err("Canvas text draft undo smoke failed".into());
    }
    app.change_history(HistoryAction::Redo);
    if app
        .history
        .text_boxes()
        .first()
        .is_none_or(|item| item.text != "Queued annotation")
    {
        return Err("Canvas text draft redo smoke failed".into());
    }
    app.use_tool(Tool::Pen);
    app.history = History::default();
    canvas.suspend_text_input();
    Ok(())
}

fn smoke_events(app: &mut App, id: SDL_WindowID) -> Result<(), String> {
    let mut e = SDL_Event::default();
    e.ptouch = SDL_PenTouchEvent {
        r#type: SDL_EVENT_PEN_DOWN,
        windowID: id,
        which: SDL_PenID(7),
        x: 90.,
        y: 160.,
        down: true,
        ..Default::default()
    };
    app.event(&e, id, [1100., 720.]);
    for i in 0..128 {
        e.paxis = SDL_PenAxisEvent {
            r#type: SDL_EVENT_PEN_AXIS,
            windowID: id,
            which: SDL_PenID(7),
            axis: SDL_PEN_AXIS_PRESSURE,
            value: i as f32 / 127.,
            x: 90. + i as f32 * 4.,
            y: 160. + (i as f32 * 0.08).sin() * 45.,
            pen_state: SDL_PEN_INPUT_DOWN,
            ..Default::default()
        };
        app.event(&e, id, [1100., 720.]);
    }
    e.ptouch = SDL_PenTouchEvent {
        r#type: SDL_EVENT_PEN_UP,
        windowID: id,
        which: SDL_PenID(7),
        x: 598.,
        y: 160.,
        down: false,
        ..Default::default()
    };
    app.event(&e, id, [1100., 720.]);
    if app.history.strokes().len() != 1
        || app.history.strokes()[0].points.len() < 128
        || app.history.strokes()[0].points[0].pressure != 0.
    {
        return Err("Pen-event smoke failed".into());
    }
    for (i, tool) in [Tool::Arrow, Tool::Rectangle, Tool::Ellipse, Tool::Marker]
        .into_iter()
        .enumerate()
    {
        app.tool = tool;
        app.color = InkColor::from_rgb8(PRESETS[i]);
        app.begin(
            Source::Mouse(LEFT_BUTTON),
            Point::new(100. + i as f32 * 200., 300., 1., [0.; 2]),
            false,
        );
        app.motion(
            Source::Mouse(LEFT_BUTTON),
            Point::new(250. + i as f32 * 200., 500., 1., [0.; 2]),
        );
        app.end(Source::Mouse(LEFT_BUTTON));
    }
    let mut proximity = SDL_Event::default();
    proximity.pproximity = SDL_PenProximityEvent {
        r#type: SDL_EVENT_PEN_PROXIMITY_OUT,
        which: SDL_PenID(7),
        ..Default::default()
    };
    app.event(&proximity, id, [1100., 720.]);
    app.tool = Tool::Pen;
    for (finger, x) in [(1, 0.15), (2, 0.45)] {
        let event = SDL_Event {
            tfinger: SDL_TouchFingerEvent {
                r#type: SDL_EVENT_FINGER_DOWN,
                touchID: SDL_TouchID(9),
                fingerID: SDL_FingerID(finger),
                windowID: id,
                x,
                y: 0.8,
                ..Default::default()
            },
        };
        app.event(&event, id, [1100., 720.]);
    }
    if app.input.touches.len() != 2 {
        return Err("Multi-touch down smoke failed".into());
    }
    for (finger, x) in [(1, 0.35), (2, 0.65)] {
        let event = SDL_Event {
            tfinger: SDL_TouchFingerEvent {
                r#type: SDL_EVENT_FINGER_UP,
                touchID: SDL_TouchID(9),
                fingerID: SDL_FingerID(finger),
                windowID: id,
                x,
                y: 0.9,
                ..Default::default()
            },
        };
        app.event(&event, id, [1100., 720.]);
    }
    if app.history.strokes().len() != 7 || !app.input.touches.is_empty() {
        return Err("Multi-touch commit smoke failed".into());
    }
    let annotation = crate::model::TextBox {
        origin: [80., 70.],
        size: [360., 80.],
        font_size: 28.,
        color: InkColor::default(),
        text: "OverInk 文字 😀".into(),
        scroll_offset: 0.,
    };
    app.history.set_text_box(None, annotation);
    app.tool = Tool::Laser;
    app.begin(
        Source::Mouse(LEFT_BUTTON),
        Point::new(88., 103., 1., [0.; 2]),
        false,
    );
    app.motion(
        Source::Mouse(LEFT_BUTTON),
        Point::new(340., 103., 1., [0.; 2]),
    );
    app.end(Source::Mouse(LEFT_BUTTON));
    Ok(())
}

#[cfg(test)]
mod touch_tests {
    use super::*;
    pub(super) fn app() -> App {
        App {
            input: CanvasInput::default(),
            pen_double: stylus::PenDoubleTap::default(),
            pen_hover_reliable: true,
            parked_input: BTreeMap::new(),
            multi: false,
            history: History::default(),
            tool: Tool::Pen,
            color: InkColor::default(),
            hex_entry: crate::color::HexEntry::new(InkColor::default()),
            picking: false,
            width: 5.,
            opacity: 1.,
            pressure: true,
            curve: 1.,
            pass: false,
            wait_for_mouse_up: false,
            hidden: false,
            board: Some(Board::White),
            display: 0,
            displays: vec![],
            pages: Pages::default(),
            frame_rate: FrameRate::Auto,
            preferences: Preferences::default(),
            text_fonts: TextFonts::default(),
            font_catalog: None,
            font_search: String::new(),
            adding_font: false,
            screenshot: Screenshot::default(),
            #[cfg(target_os = "linux")]
            gnome_guide: None,
            language: Language::English,
            suspended: false,
            frozen: false,
            panel: None,
            panel_retiring: None,
            touch_enabled: true,
            status: Status::default(),
            path: String::new(),
            save_path: PathBuf::new(),
            last_save: Instant::now(),
        }
    }
    fn finger(app: &mut App, ty: SDL_EventType, device: u64, id: u64, x: f32, y: f32) {
        let event = SDL_Event {
            tfinger: SDL_TouchFingerEvent {
                r#type: ty,
                touchID: SDL_TouchID(device),
                fingerID: SDL_FingerID(id),
                windowID: if ty == SDL_EVENT_FINGER_CANCELED {
                    SDL_WindowID(0)
                } else {
                    SDL_WindowID(1)
                },
                x,
                y,
                ..Default::default()
            },
        };
        app.event(&event, SDL_WindowID(1), [800., 600.]);
    }

    #[test]
    fn failed_preference_save_restores_the_custom_screenshot_folder() {
        use crate::appearance::ThemeMode;

        let mut a = app();
        let folder = Path::new("Custom screenshots");
        a.preferences.screenshot_folder = Some(folder.to_path_buf());
        for reset_screenshot_folder in [false, true] {
            let previous = a.preferences.panel_values();
            a.preferences.theme = ThemeMode::Dark;
            update_preferences(
                &mut a,
                Path::new(""),
                previous,
                reset_screenshot_folder,
                false,
            );
            assert_eq!(a.preferences.theme, ThemeMode::System);
            assert_eq!(a.preferences.screenshot_folder.as_deref(), Some(folder));
        }
    }

    #[test]
    fn text_tool_accepts_ink_cleanup_events_and_rejects_new_strokes() {
        let mut a = app();
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.1, 0.1);
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 2, 0.3, 0.1);
        a.begin(
            Source::Mouse(LEFT_BUTTON),
            Point::new(30., 30., 1., [0.; 2]),
            false,
        );
        a.tool = Tool::Text;
        finger(&mut a, SDL_EVENT_FINGER_UP, 1, 1, 0.2, 0.1);
        finger(&mut a, SDL_EVENT_FINGER_CANCELED, 1, 2, 0.3, 0.1);
        let overlay = SDL_WindowID(1);
        a.event(
            &SDL_Event {
                window: SDL_WindowEvent {
                    r#type: SDL_EVENT_WINDOW_FOCUS_LOST,
                    windowID: overlay,
                    ..Default::default()
                },
            },
            overlay,
            [800., 600.],
        );
        assert!(!a.input.has_contacts());
        assert_eq!(a.history.strokes().len(), 2);

        a.begin(
            Source::Mouse(LEFT_BUTTON),
            Point::new(30., 30., 1., [0.; 2]),
            false,
        );
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 3, 0.4, 0.1);
        assert!(!a.input.has_contacts());
        assert!(a.history.active.is_none());
    }
    #[test]
    fn mouse_release_supplies_the_last_ink_and_shape_sample() {
        let mut a = app();
        let window = SDL_WindowID(1);
        for tool in [Tool::Pen, Tool::Line] {
            a.use_tool(tool);
            for (kind, x) in [
                (SDL_EVENT_MOUSE_BUTTON_DOWN, 20.),
                (SDL_EVENT_MOUSE_BUTTON_UP, 90.),
            ] {
                a.event(
                    &SDL_Event {
                        button: SDL_MouseButtonEvent {
                            r#type: kind,
                            windowID: window,
                            button: LEFT_BUTTON,
                            x,
                            y: 80.,
                            ..Default::default()
                        },
                    },
                    window,
                    [800., 600.],
                );
            }
            assert_eq!(
                a.history
                    .strokes()
                    .last()
                    .and_then(|stroke| stroke.points.last())
                    .map(|p| p.x),
                Some(90.)
            );
        }
    }

    #[test]
    fn mouse_buttons_own_their_contacts_and_erase_is_one_edit() {
        fn button(a: &mut App, kind: SDL_EventType, button: u8, x: f32) {
            a.event(
                &SDL_Event {
                    button: SDL_MouseButtonEvent {
                        r#type: kind,
                        windowID: SDL_WindowID(1),
                        button,
                        x,
                        y: 80.,
                        ..Default::default()
                    },
                },
                SDL_WindowID(1),
                [800., 600.],
            );
        }
        let mut a = app();
        button(&mut a, SDL_EVENT_MOUSE_BUTTON_DOWN, LEFT_BUTTON, 250.);
        button(
            &mut a,
            SDL_EVENT_MOUSE_BUTTON_UP,
            SDL_BUTTON_MIDDLE as u8,
            250.,
        );
        assert!(a.history.active.is_some());
        button(&mut a, SDL_EVENT_MOUSE_BUTTON_UP, LEFT_BUTTON, 250.);
        button(&mut a, SDL_EVENT_MOUSE_BUTTON_DOWN, LEFT_BUTTON, 100.);
        // The right button commits the open left stroke before erasing.
        button(&mut a, SDL_EVENT_MOUSE_BUTTON_DOWN, RIGHT_BUTTON, 100.);
        button(&mut a, SDL_EVENT_MOUSE_BUTTON_UP, LEFT_BUTTON, 100.);
        a.motion(
            Source::Mouse(RIGHT_BUTTON),
            Point::new(250., 80., 1., [0.; 2]),
        );
        a.end(Source::Mouse(RIGHT_BUTTON));
        assert!(a.history.active.is_none() && a.history.strokes().is_empty());
        a.history.undo();
        assert_eq!(a.history.strokes().len(), 2);
        a.history.undo();
        assert_eq!(a.history.strokes().len(), 1);
    }
    fn add_ink(a: &mut App, xs: &[f32]) {
        for &x in xs {
            let source = Source::Mouse(LEFT_BUTTON);
            a.begin(source, Point::new(x, 60., 1., [0.; 2]), false);
            a.end(source);
        }
    }
    #[test]
    fn escape_cancels_erase_preview_without_changing_redo() {
        let mut a = app();
        add_ink(&mut a, &[80., 240.]);
        a.history.undo();
        a.history.changed = false;
        a.use_tool(Tool::Eraser);
        a.begin(
            Source::Mouse(LEFT_BUTTON),
            Point::new(80., 60., 1., [0.; 2]),
            false,
        );
        let mut fragments = 0;
        assert!(Erasure::preview(
            &a.history.strokes()[0],
            0,
            a.input.pending_erasures.values(),
            &a.history,
            |_, _, _| fragments += 1,
        ));
        assert_eq!(fragments, 0);
        assert_eq!(a.history.strokes().len(), 1);
        a.keyboard(
            &SDL_Event {
                key: SDL_KeyboardEvent {
                    r#type: SDL_EVENT_KEY_DOWN,
                    key: SDLK_ESCAPE,
                    ..Default::default()
                },
            },
            false,
        );
        assert!(a.input.pending_erasures.is_empty());
        assert!(a.input.contact.is_none() && !a.history.changed);
        a.history.redo();
        assert_eq!(a.history.strokes().len(), 2);
    }
    #[test]
    fn history_shortcuts_cancel_a_touch_erase_before_changing_indices() {
        let mut a = app();
        add_ink(&mut a, &[80., 240.]);
        a.use_tool(Tool::Eraser);
        for (key, expected) in [(SDLK_Z, 1), (SDLK_Y, 2)] {
            finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.1, 0.1);
            assert_eq!(a.input.pending_erasures.len(), 1);
            a.keyboard(
                &SDL_Event {
                    key: SDL_KeyboardEvent {
                        r#type: SDL_EVENT_KEY_DOWN,
                        key,
                        r#mod: if cfg!(target_os = "macos") {
                            SDL_KMOD_LGUI
                        } else {
                            SDL_KMOD_LCTRL
                        },
                        ..Default::default()
                    },
                },
                false,
            );
            assert!(a.input.pending_erasures.is_empty());
            finger(&mut a, SDL_EVENT_FINGER_UP, 1, 1, 0.1, 0.1);
            assert_eq!(a.history.strokes().len(), expected);
            assert_eq!(a.history.strokes()[0].points[0].x, 80.);
        }
    }

    #[test]
    fn wide_output_tracks_visible_ink_through_commit_and_undo() {
        use crate::color::Space;

        let mut a = app();
        assert!(!a.has_wide_ink());
        add_ink(&mut a, &[80.]);
        assert!(!a.has_wide_ink());
        a.color = InkColor::from_channels([0, 255, 0], Space::DisplayP3);
        a.begin(Source::Pen(1), Point::new(70., 80., 1., [0.; 2]), false);
        assert!(a.has_wide_ink());
        a.end(Source::Pen(1));
        assert!(a.has_wide_ink());
        a.history.undo();
        assert!(!a.has_wide_ink());
        a.history.redo();
        assert!(a.has_wide_ink());
    }
    #[test]
    fn finger_cancel_and_palm_rejection_discard_only_their_erase_previews() {
        let mut a = app();
        add_ink(&mut a, &[80., 240., 480.]);
        a.use_tool(Tool::Eraser);
        a.begin(
            Source::Mouse(RIGHT_BUTTON),
            Point::new(240., 60., 1., [0.; 2]),
            true,
        );
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.1, 0.1);
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 2, 0.6, 0.1);
        assert_eq!(a.input.pending_erasures.len(), 3);
        finger(&mut a, SDL_EVENT_FINGER_CANCELED, 1, 1, 0.1, 0.1);
        assert_eq!(a.input.pending_erasures.len(), 2);
        assert_eq!(a.history.strokes().len(), 3);
        a.event(
            &SDL_Event {
                pproximity: SDL_PenProximityEvent {
                    r#type: SDL_EVENT_PEN_PROXIMITY_IN,
                    which: SDL_PenID(7),
                    windowID: SDL_WindowID(1),
                    ..Default::default()
                },
            },
            SDL_WindowID(1),
            [800., 600.],
        );
        assert!(a.input.touches.is_empty());
        assert_eq!(a.input.pending_erasures.len(), 1);
        a.end(Source::Mouse(RIGHT_BUTTON));
        assert_eq!(
            a.history
                .strokes()
                .iter()
                .map(|s| s.points[0].x)
                .collect::<Vec<_>>(),
            [80., 480.]
        );
        a.history.undo();
        assert_eq!(a.history.strokes().len(), 3);
    }
    #[test]
    fn concurrent_erasers_commit_independently_after_indices_shift() {
        let mut a = app();
        add_ink(&mut a, &[80., 240., 480.]);
        a.use_tool(Tool::Eraser);
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.1, 0.1);
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 2, 0.6, 0.1);
        finger(&mut a, SDL_EVENT_FINGER_UP, 1, 1, 0.1, 0.1);
        finger(&mut a, SDL_EVENT_FINGER_UP, 1, 2, 0.6, 0.1);
        assert_eq!(a.history.strokes().len(), 1);
        assert_eq!(a.history.strokes()[0].points[0].x, 240.);
        a.history.undo();
        assert_eq!(a.history.strokes().len(), 2);
        a.history.undo();
        assert_eq!(a.history.strokes().len(), 3);
    }
    #[test]
    fn concurrent_erases_split_one_stroke_and_undo_independently() {
        let mut a = app();
        let mouse = Source::Mouse(LEFT_BUTTON);
        a.begin(mouse, Point::new(10., 60., 0.2, [0.; 2]), false);
        a.motion(mouse, Point::new(700., 60., 0.8, [45., 0.]));
        a.end(mouse);
        a.use_tool(Tool::Eraser);
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.1, 0.1);
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 2, 0.6, 0.1);
        let mut fragments = 0;
        assert!(Erasure::preview(
            &a.history.strokes()[0],
            0,
            a.input.pending_erasures.values(),
            &a.history,
            |_, _, _| fragments += 1,
        ));
        assert_eq!(fragments, 3);
        finger(&mut a, SDL_EVENT_FINGER_UP, 1, 1, 0.1, 0.1);
        assert_eq!(a.history.strokes().len(), 2);
        assert_eq!(a.history.point_count(), 4);
        finger(&mut a, SDL_EVENT_FINGER_UP, 1, 2, 0.6, 0.1);
        let strokes = a.history.strokes();
        assert_eq!(strokes.len(), 3);
        assert_eq!(a.history.point_count(), 6);
        assert_eq!(strokes[0].points[0].x, 10.);
        assert_eq!(strokes[2].points.last().map(|point| point.x), Some(700.));
        for (left, right, x) in [
            (&strokes[0], &strokes[1], 80.),
            (&strokes[1], &strokes[2], 480.),
        ] {
            assert!(left.points.last().is_some_and(|point| point.x < x) && right.points[0].x > x);
        }
        a.history.undo();
        assert_eq!(a.history.strokes().len(), 2);
        assert_eq!(a.history.point_count(), 4);
        a.history.undo();
        assert_eq!(a.history.strokes().len(), 1);
        assert_eq!(a.history.point_count(), 2);
        a.history.redo();
        a.history.redo();
        assert_eq!(a.history.strokes().len(), 3);
        assert_eq!(a.history.point_count(), 6);
    }
    #[test]
    fn pen_tilt_before_pressure_and_tool_changes_keep_proximity() {
        let mut a = app();
        let id = SDL_WindowID(1);
        let size = [800., 600.];
        a.event(
            &SDL_Event {
                ptouch: SDL_PenTouchEvent {
                    r#type: SDL_EVENT_PEN_DOWN,
                    windowID: id,
                    which: SDL_PenID(4),
                    x: 100.,
                    y: 80.,
                    down: true,
                    ..Default::default()
                },
            },
            id,
            size,
        );
        a.event(
            &SDL_Event {
                paxis: SDL_PenAxisEvent {
                    r#type: SDL_EVENT_PEN_AXIS,
                    windowID: id,
                    which: SDL_PenID(4),
                    x: 200.,
                    y: 80.,
                    axis: SDL_PEN_AXIS_XTILT,
                    value: 20.,
                    pen_state: SDL_PEN_INPUT_DOWN,
                    ..Default::default()
                },
            },
            id,
            size,
        );
        let Some(active) = a.history.active.as_ref() else {
            panic!("Expected an active stroke after the pen-axis event");
        };
        let points = &active.points;
        assert_eq!(points.len(), 2);
        assert!(points.iter().all(|p| p.pressure == 0.5));
        a.use_tool(Tool::Pencil);
        a.reset_contacts();
        a.history.clear();
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 5, 0.4, 0.4);
        assert!(a.input.touches.is_empty() && a.input.pen_proximity.contains_key(&4));
    }
    #[test]
    fn first_pen_pressure_replaces_fallback_and_stationary_samples_merge() {
        let mut app = app();
        app.tool = Tool::Pencil;
        let id = SDL_WindowID(1);
        let pen = SDL_PenID(4);
        let size = [800., 600.];
        let axis = |app: &mut App, axis, value, x, pen_state| {
            app.event(
                &SDL_Event {
                    paxis: SDL_PenAxisEvent {
                        r#type: SDL_EVENT_PEN_AXIS,
                        windowID: id,
                        which: pen,
                        axis,
                        value,
                        x,
                        y: 80.,
                        pen_state,
                        ..Default::default()
                    },
                },
                id,
                size,
            );
        };
        let contact = |app: &mut App, down, x| {
            app.event(
                &SDL_Event {
                    ptouch: SDL_PenTouchEvent {
                        r#type: if down {
                            SDL_EVENT_PEN_DOWN
                        } else {
                            SDL_EVENT_PEN_UP
                        },
                        windowID: id,
                        which: pen,
                        x,
                        y: 80.,
                        down,
                        ..Default::default()
                    },
                },
                id,
                size,
            );
        };
        let pressure = SDL_PEN_AXIS_PRESSURE;
        let down = SDL_PEN_INPUT_DOWN;
        let hover = Default::default();
        axis(&mut app, pressure, 0., 100., hover);
        contact(&mut app, true, 100.);
        axis(&mut app, SDL_PEN_AXIS_XTILT, 20., 101., down);
        axis(&mut app, pressure, 0.02, 101., down);
        axis(&mut app, pressure, 0.7, 130., down);
        axis(&mut app, pressure, 0.8, 130., down);
        axis(&mut app, SDL_PEN_AXIS_XTILT, 60., 130., down);
        axis(&mut app, pressure, 0.01, 130., down);
        contact(&mut app, false, 130.);
        let points = &app.history.strokes()[0].points;
        assert_eq!(points.len(), 3);
        assert_eq!([points[0].pressure, points[1].pressure], [0.02; 2]);
        assert_eq!(points[2].pressure, 0.8);
        assert_eq!(points[2].tilt[0], 60.);

        // Windows can report the first nonzero pressure before the down event.
        axis(&mut app, pressure, 0.03, 200., hover);
        contact(&mut app, true, 200.);
        axis(&mut app, pressure, 0.9, 240., down);
        contact(&mut app, false, 240.);
        assert_eq!(app.history.strokes()[1].points[0].pressure, 0.03);
    }
    #[test]
    fn laser_trails_are_separate_across_releases_and_fingers() {
        let mut a = app();
        a.tool = Tool::Laser;
        for x in [20., 400.] {
            let mouse = Source::Mouse(LEFT_BUTTON);
            a.begin(mouse, Point::new(x, 10., 1., [0.; 2]), false);
            a.motion(mouse, Point::new(x, 20., 1., [0.; 2]));
            a.end(mouse);
        }
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.3, 0.1);
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 2, 0.8, 0.1);
        finger(&mut a, SDL_EVENT_FINGER_MOTION, 1, 1, 0.3, 0.3);
        finger(&mut a, SDL_EVENT_FINGER_MOTION, 1, 2, 0.8, 0.3);
        finger(&mut a, SDL_EVENT_FINGER_UP, 1, 1, 0.3, 0.5);
        finger(&mut a, SDL_EVENT_FINGER_UP, 1, 2, 0.8, 0.5);
        assert_eq!(a.input.laser.len(), 4);
        assert!(a.input.laser.values().all(|trail| {
            trail.len() >= 2
                && trail
                    .iter()
                    .all(|sample| sample.point.x == trail[0].point.x)
        }));
        assert!(a.history.strokes().is_empty());
    }
    #[test]
    fn mouse_commits_the_unfinished_stroke_and_any_tool_resumes_drawing() {
        let mut a = app();
        a.begin(
            Source::Mouse(LEFT_BUTTON),
            Point::new(10., 20., 0.5, [0.; 2]),
            false,
        );
        a.motion(
            Source::Mouse(LEFT_BUTTON),
            Point::new(50., 60., 0.7, [0.; 2]),
        );
        a.use_mouse();
        assert!(a.pass);
        assert!(a.history.active.is_none());
        assert!(a.input.contact.is_none());
        assert_eq!(a.history.strokes().len(), 1);
        assert_eq!(a.history.strokes()[0].points.len(), 2);
        a.motion(
            Source::Mouse(LEFT_BUTTON),
            Point::new(90., 90., 1., [0.; 2]),
        );
        a.begin(
            Source::Mouse(LEFT_BUTTON),
            Point::new(100., 100., 1., [0.; 2]),
            false,
        );
        assert!(a.history.active.is_none());
        for tool in Tool::ALL {
            a.hidden = true;
            a.use_tool(tool);
            assert!(!a.pass && !a.hidden);
            assert_eq!(a.tool, tool);
            a.use_mouse();
        }
        assert_eq!(a.history.strokes().len(), 1);
        assert_eq!(a.history.strokes()[0].points.len(), 2);
    }
    #[test]
    fn controller_area_rejects_pen_touch_and_eraser_edits() {
        let mut a = app();
        a.input.protected = Some(crate::controller::Rect {
            x: 100,
            y: 100,
            w: 300,
            h: 200,
        });
        a.begin(Source::Pen(1), Point::new(150., 150., 1., [0.; 2]), false);
        assert!(a.history.active.is_none());
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.2, 0.3);
        assert!(a.input.touches.is_empty());
        a.begin(
            Source::Mouse(LEFT_BUTTON),
            Point::new(50., 150., 1., [0.; 2]),
            false,
        );
        a.motion(
            Source::Mouse(LEFT_BUTTON),
            Point::new(150., 150., 1., [0.; 2]),
        );
        assert!(a.history.active.is_none());
        assert_eq!(a.history.strokes().len(), 1);
        assert!(a.history.strokes()[0].points.iter().all(|p| p.x < 100.));
        a.use_tool(Tool::Eraser);
        let count = a.history.strokes().len();
        a.begin(
            Source::Mouse(LEFT_BUTTON),
            Point::new(150., 150., 1., [0.; 2]),
            true,
        );
        assert_eq!(a.history.strokes().len(), count);
    }

    #[test]
    fn fast_pointer_crossing_stops_ink_and_eraser_at_the_toolbar() {
        for source in [Source::Mouse(LEFT_BUTTON), Source::Pen(1)] {
            let mut a = app();
            a.input.protected = Some(crate::controller::Rect {
                x: 100,
                y: 100,
                w: 56,
                h: 100,
            });
            let p = |x| Point::new(x, 150., 1., [0.; 2]);
            a.begin(source, p(45.), false);
            a.motion(source, p(65.));
            a.motion(source, p(230.));
            assert!(a.input.contact.is_none());
            assert_eq!(
                a.history.strokes()[0].points.last().map(|point| point.x),
                Some(65.)
            );

            let far_side = Stroke {
                points: vec![p(175.), p(215.)],
                ..a.stroke(Tool::Pen)
            };
            a.history.append(std::iter::once(far_side));
            let far_side = a.history.strokes()[1].clone();
            a.begin(source, p(75.), true);
            a.motion(source, p(230.));
            assert!(a.input.contact.is_none());
            assert_eq!(a.history.strokes().len(), 2);
            assert!(std::sync::Arc::ptr_eq(&a.history.strokes()[1], &far_side));
        }
    }

    #[test]
    fn touch_shapes_keep_one_anchor_across_the_toolbar() {
        for tool in Tool::ALL.into_iter().filter(|tool| tool.is_shape()) {
            let mut a = app();
            a.use_tool(tool);
            a.input.protected = Some(crate::controller::Rect {
                x: 100,
                y: 100,
                w: 56,
                h: 100,
            });
            finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.05, 0.25);
            finger(&mut a, SDL_EVENT_FINGER_MOTION, 1, 1, 0.1, 0.25);
            finger(&mut a, SDL_EVENT_FINGER_MOTION, 1, 1, 0.15, 0.25);
            finger(&mut a, SDL_EVENT_FINGER_MOTION, 1, 1, 0.45, 0.25);
            finger(&mut a, SDL_EVENT_FINGER_UP, 1, 1, 0.5, 0.3);
            let [shape] = a.history.strokes() else {
                panic!("expected one unbroken shape");
            };
            assert_eq!(shape.tool, tool);
            assert_eq!(shape.points.len(), 2);
            assert_eq!((shape.points[0].x, shape.points[1].x), (40., 400.));
        }
    }

    #[test]
    fn sample_limit_opens_a_panel_for_pointer_touch_and_rejected_erase() {
        let mut a = app();
        let p = |x, y| Point::new(x, y, 1., [0.; 2]);
        a.history.set_document(
            crate::model::Document {
                strokes: vec![
                    Stroke {
                        points: vec![p(1000., 1000.); MAX_POINTS - 2],
                        ..a.stroke(Tool::Pen)
                    }
                    .into(),
                    Stroke {
                        points: vec![p(20., 50.), p(120., 50.)],
                        ..a.stroke(Tool::Pen)
                    }
                    .into(),
                ],
                ..crate::model::Document::default()
            },
            true,
        );
        let panel = Some(crate::toolbar::Panel::Settings);
        let mouse = Source::Mouse(LEFT_BUTTON);
        a.begin(mouse, p(70., 50.), false);
        assert!(a.input.contact.is_none());
        assert_eq!(a.panel, panel);
        assert!(a.status.get(Language::English).contains("limit reached"));

        a.panel = None;
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.1, 0.1);
        assert!(a.input.touches.is_empty());
        assert_eq!(a.panel, panel);
        assert!(a.status.get(Language::English).contains("limit reached"));

        a.panel = None;
        a.begin(mouse, p(70., 50.), true);
        a.end(mouse);
        assert_eq!(a.history.strokes().len(), 2);
        assert_eq!(a.history.point_count(), MAX_POINTS);
        assert!(!a.history.can_undo());
        assert_eq!(a.panel, panel);
        assert!(
            a.status
                .get(Language::English)
                .contains("erase would exceed")
        );
    }

    #[test]
    fn touch_ink_crossing_the_controller_creates_two_fragments_and_one_undo() {
        let mut a = app();
        a.input.protected = Some(crate::controller::Rect {
            x: 100,
            y: 100,
            w: 200,
            h: 100,
        });
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.05, 0.25);
        finger(&mut a, SDL_EVENT_FINGER_MOTION, 1, 1, 0.1, 0.25);
        // The touch jumps to the far side without a sample inside the toolbar.
        finger(&mut a, SDL_EVENT_FINGER_MOTION, 1, 1, 0.45, 0.25);
        finger(&mut a, SDL_EVENT_FINGER_UP, 1, 1, 0.5, 0.25);
        let [left, right] = a.history.strokes() else {
            panic!("expected two ink fragments");
        };
        assert_eq!(left.points.len(), 2);
        assert_eq!(right.points.len(), 2);
        assert!(left.points.iter().all(|p| p.x < 100.));
        assert!(right.points.iter().all(|p| p.x > 300.));
        assert_eq!(a.history_buttons(), [true, false, true]);
        a.history.undo();
        assert_eq!(a.history_buttons(), [false, true, false]);
    }

    #[test]
    fn touch_laser_breaks_at_the_controller_without_losing_the_fading_trail() {
        let mut a = app();
        a.input.protected = Some(crate::controller::Rect {
            x: 100,
            y: 100,
            w: 200,
            h: 100,
        });
        a.use_tool(Tool::Laser);
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.05, 0.25);
        finger(&mut a, SDL_EVENT_FINGER_MOTION, 1, 1, 0.1, 0.25);
        finger(&mut a, SDL_EVENT_FINGER_MOTION, 1, 1, 0.2, 0.25);
        finger(&mut a, SDL_EVENT_FINGER_MOTION, 1, 1, 0.45, 0.25);
        finger(&mut a, SDL_EVENT_FINGER_UP, 1, 1, 0.5, 0.25);
        let Some(trail) = a.input.laser.values().next() else {
            panic!("Expected the fading laser trail");
        };
        assert_eq!(trail.len(), 4);
        assert!(trail[0].starts_segment && !trail[1].starts_segment);
        assert!(trail[2].starts_segment && !trail[3].starts_segment);
        assert!(trail[1].point.x < 100. && trail[2].point.x > 300.);
    }
    #[test]
    fn startup_uses_mouse_mode_and_space_restores_the_pen() -> Result<(), Box<dyn std::error::Error>>
    {
        let state = tempfile::tempdir()?;
        let mut app = App::new(
            false,
            0,
            vec![screen(10, 0, 60.)],
            state.path(),
            Preferences::default(),
        );
        assert!(app.pass);
        assert!(!app.wait_for_mouse_up);
        assert!(app.mouse_ready());
        assert_eq!(app.tool, Tool::Pen);
        assert!(!app.hidden);

        let space = SDL_Event {
            key: SDL_KeyboardEvent {
                r#type: SDL_EVENT_KEY_DOWN,
                key: SDLK_SPACE,
                ..Default::default()
            },
        };
        assert!(app.keyboard(&space, false).mode);
        assert!(!app.pass);
        assert_eq!(app.tool, Tool::Pen);
        assert!(app.keyboard(&space, false).mode);
        assert!(app.pass);
        Ok(())
    }

    #[test]
    fn tool_hotkeys_and_space_switch_between_mouse_and_drawing() {
        let mut a = app();
        a.use_mouse();
        for (key, tool) in [
            (SDLK_P, Tool::Pen),
            (SDLK_B, Tool::Pencil),
            (SDLK_E, Tool::Eraser),
        ] {
            let event = SDL_Event {
                key: SDL_KeyboardEvent {
                    r#type: SDL_EVENT_KEY_DOWN,
                    key,
                    ..Default::default()
                },
            };
            assert!(a.keyboard(&event, false).mode);
            assert!(!a.pass);
            assert_eq!(a.tool, tool);
            let space = SDL_Event {
                key: SDL_KeyboardEvent {
                    r#type: SDL_EVENT_KEY_DOWN,
                    key: SDLK_SPACE,
                    ..Default::default()
                },
            };
            assert!(a.keyboard(&space, false).mode);
            assert!(a.pass);
        }
    }
    fn screen(id: u32, x: i32, refresh: f64) -> Display {
        Display {
            id,
            name: format!("Screen {id}").into(),
            bounds: [x, 0, 1920, 1080],
            refresh,
            scale: 1.0,
        }
    }
    #[test]
    fn display_selection_survives_a_refresh_without_controller_movement() {
        let mut a = app();
        let displays = || vec![screen(10, 0, 60.0), screen(20, 1920, 120.0)];
        a.displays = displays();
        a.pages = Pages::new(Some(20)); // selected by --display 2
        a.refresh_displays(displays(), None);
        assert_eq!(a.pages.active, Some(20));
        a.refresh_displays(displays(), Some(10)); // settings selection
        a.refresh_displays(displays(), None);
        assert_eq!(a.pages.active, Some(10));
        a.refresh_displays(displays(), Some(20)); // toolbar actually crosses screens
        assert_eq!(a.pages.active, Some(20));
    }
    #[test]
    fn controller_moves_between_pages_and_refresh_rates_without_mixing_strokes() {
        let mut a = app();
        a.displays = vec![screen(10, 0, 60.0), screen(20, 1920, 120.0)];
        a.pages = Pages::new(Some(10));
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.1, 0.1);
        finger(&mut a, SDL_EVENT_FINGER_UP, 1, 1, 0.2, 0.2);
        let (layout, removed) =
            a.refresh_displays(vec![screen(20, 1920, 120.0), screen(10, 0, 60.0)], Some(20));
        assert!(layout);
        assert!(!removed);
        assert!(a.history.strokes().is_empty());
        assert_eq!(a.frame_rate.hz(a.refresh_hz()), 120.0);
        a.refresh_displays(vec![screen(20, 1920, 90.0), screen(10, 0, 60.0)], Some(10));
        assert_eq!(a.history.strokes().len(), 1);
        assert_eq!(a.pages.active, Some(10));
        assert_eq!(a.display, 1);
        a.refresh_displays(vec![screen(20, 1920, 90.0), screen(10, 0, 60.0)], Some(20));
        assert_eq!(a.refresh_hz(), 90.0);
    }
    #[test]
    fn unplugging_clears_contacts_and_cannot_be_undone_or_draw_on_a_missing_screen() {
        let mut a = app();
        a.displays = vec![screen(10, 0, 60.0)];
        a.pages = Pages::new(Some(10));
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.1, 0.1);
        let (layout, removed) = a.refresh_displays(vec![], None);
        assert!(layout && removed && a.suspended);
        assert!(a.input.touches.is_empty());
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.2, 0.2);
        a.history.undo();
        a.history.redo();
        assert!(a.history.strokes().is_empty());
        assert!(a.input.touches.is_empty());
        a.refresh_displays(vec![screen(30, 0, 60.0)], Some(30));
        assert!(!a.suspended);
        assert!(a.history.strokes().is_empty());
    }
    #[test]
    fn multi_window_touches_and_unplug_are_local_to_their_output() {
        let left = || screen(10, 0, 60.0);
        let right = || screen(20, 1920, 120.0);
        let mut a = app();
        a.multi = true;
        a.refresh_displays(vec![left(), right()], Some(10));
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.1, 0.1);
        a.select_page(20);
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 2, 2, 0.25, 0.1);
        a.on_page(Some(10), |left_page| {
            assert!(left_page.input.has_contacts());
            finger(left_page, SDL_EVENT_FINGER_UP, 1, 1, 0.1, 0.2);
            assert_eq!(left_page.history.strokes()[0].points[0].x, 80.);
        });
        assert_eq!(a.pages.active, Some(20));
        assert!(a.input.has_contacts());
        finger(&mut a, SDL_EVENT_FINGER_UP, 2, 2, 0.25, 0.2);
        assert_eq!(a.history.strokes()[0].points[0].x, 200.);
        a.refresh_displays(vec![right()], None);
        a.refresh_displays(vec![left(), right()], None);
        a.select_page(10);
        a.history.undo();
        assert!(a.history.strokes().is_empty());
        a.select_page(20);
        assert_eq!(a.history.strokes()[0].points[0].x, 200.);
    }

    #[test]
    fn session_recovery_is_opt_in_and_respects_explicit_settings()
    -> Result<(), Box<dyn std::error::Error>> {
        let state = std::env::temp_dir().join(format!(
            "overink-session-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos(),
        ));
        let displays = || vec![screen(10, 0, 60.0), screen(20, 1920, 120.0)];
        let opted_in = || Preferences {
            restore_session: Some(true),
            ..Preferences::default()
        };
        let mut a = App::new(true, 0, displays(), &state, opted_in());
        a.use_tool(Tool::Pen);
        add_ink(&mut a, &[120.]);
        a.select_page(20);
        add_ink(&mut a, &[440.]);
        a.save();
        a.finish_session()?;
        assert!(a.save_path.is_file());
        assert!(Path::new(&a.path).is_file());

        let resumed = App::new(true, 1, displays(), &state, opted_in());
        assert_eq!(resumed.history.strokes()[0].points[0].x, 440.);
        let old_session = std::fs::read(&a.save_path)?;
        let mut default_off = App::new(true, 1, displays(), &state, Preferences::default());
        assert!(default_off.history.strokes().is_empty());
        default_off.finish_session()?;
        assert_eq!(std::fs::read(&a.save_path)?, old_session);
        let previous = default_off.preferences.panel_values();
        default_off.preferences.restore_session = Some(true);
        update_preferences(
            &mut default_off,
            &state.join("ui.json"),
            previous,
            false,
            false,
        );
        default_off.finish_session()?;
        assert_eq!(std::fs::read(&a.save_path)?, old_session);
        Preferences {
            restore_session: Some(false),
            ..Preferences::default()
        }
        .save(&state.join("ui.json"))?;
        let mut private = App::new(
            true,
            1,
            displays(),
            &state,
            Preferences::load(&state.join("ui.json")),
        );
        assert!(private.history.strokes().is_empty());
        private.use_tool(Tool::Pen);
        add_ink(&mut private, &[640.]);
        private.finish_session()?;
        assert!(!private.save_path.exists());
        assert!(Path::new(&private.path).is_file());
        private.load();
        assert_eq!(private.history.strokes()[0].points[0].x, 440.);
        std::fs::remove_dir_all(state)?;
        Ok(())
    }
    #[test]
    fn svg_export_creates_the_default_directory_on_first_launch()
    -> Result<(), Box<dyn std::error::Error>> {
        let state = std::env::temp_dir().join(format!("overink-svg-export-{}", std::process::id()));
        let mut app = App::new(
            true,
            0,
            vec![screen(10, 0, 60.)],
            &state,
            Preferences::default(),
        );
        assert!(!state.exists());
        app.use_tool(Tool::Pen);
        add_ink(&mut app, &[20., 40.]);
        app.export();
        let svg = std::fs::read_to_string(Path::new(&app.path).with_extension("svg"))?;
        assert!(svg.starts_with("<svg"));
        assert!(svg.contains("<path"));
        std::fs::remove_dir_all(state)?;
        Ok(())
    }
    #[test]
    fn finger_stroke_is_saved_in_logical_units_without_fake_pen_pressure() {
        let mut a = app();
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 3, 0.1, 0.2);
        finger(&mut a, SDL_EVENT_FINGER_MOTION, 1, 3, 0.5, 0.5);
        finger(&mut a, SDL_EVENT_FINGER_UP, 1, 3, 0.5, 0.5);
        assert!(a.input.touches.is_empty());
        let s = &a.history.strokes()[0];
        assert_eq!(s.points.len(), 2);
        assert_eq!([s.points[1].x, s.points[1].y], [400., 300.]);
        assert!(!s.pressure_enabled);
        a.history.undo();
        assert!(a.history.strokes().is_empty());
        a.history.redo();
        assert_eq!(a.history.strokes().len(), 1);
    }
    #[test]
    fn multiple_fingers_and_devices_do_not_join_strokes() {
        let mut a = app();
        for (d, f, x) in [(1, 1, 0.1), (1, 2, 0.4), (2, 1, 0.7)] {
            finger(&mut a, SDL_EVENT_FINGER_DOWN, d, f, x, 0.1);
        }
        assert_eq!(a.input.touches.len(), 3);
        for (d, f, x) in [(1, 1, 0.1), (1, 2, 0.4), (2, 1, 0.7)] {
            finger(&mut a, SDL_EVENT_FINGER_UP, d, f, x, 0.7);
        }
        assert_eq!(a.history.strokes().len(), 3);
        for s in a.history.strokes() {
            assert_eq!(s.points[0].x, s.points[1].x);
        }
    }
    #[test]
    fn canceled_and_focus_lost_contacts_are_discarded() {
        let mut a = app();
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.2, 0.2);
        finger(&mut a, SDL_EVENT_FINGER_CANCELED, 1, 1, 0.2, 0.2);
        assert!(a.input.touches.is_empty() && a.history.strokes().is_empty());
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 2, 0.2, 0.2);
        a.event(
            &SDL_Event {
                window: SDL_WindowEvent {
                    r#type: SDL_EVENT_WINDOW_FOCUS_LOST,
                    windowID: SDL_WindowID(1),
                    ..Default::default()
                },
            },
            SDL_WindowID(1),
            [800., 600.],
        );
        finger(&mut a, SDL_EVENT_FINGER_UP, 1, 2, 0.5, 0.5);
        assert!(a.input.touches.is_empty() && a.history.strokes().is_empty());
    }
    #[test]
    fn pen_proximity_rejects_palms_and_requires_a_new_finger_down() {
        let mut a = app();
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.2, 0.2);
        let pen = |ty| SDL_Event {
            pproximity: SDL_PenProximityEvent {
                r#type: ty,
                which: SDL_PenID(7),
                windowID: SDL_WindowID(1),
                ..Default::default()
            },
        };
        a.event(
            &pen(SDL_EVENT_PEN_PROXIMITY_IN),
            SDL_WindowID(1),
            [800., 600.],
        );
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 2, 0.3, 0.3);
        assert!(a.input.touches.is_empty());
        a.event(
            &pen(SDL_EVENT_PEN_PROXIMITY_OUT),
            SDL_WindowID(1),
            [800., 600.],
        );
        finger(&mut a, SDL_EVENT_FINGER_UP, 1, 1, 0.4, 0.4);
        assert!(a.history.strokes().is_empty());
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 3, 0.2, 0.2);
        finger(&mut a, SDL_EVENT_FINGER_UP, 1, 3, 0.4, 0.4);
        assert_eq!(a.history.strokes().len(), 1);
    }
    #[test]
    fn emulated_touch_mouse_packets_are_ignored() {
        let mut a = app();
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.2, 0.2);
        let event = SDL_Event {
            button: SDL_MouseButtonEvent {
                r#type: SDL_EVENT_MOUSE_BUTTON_DOWN,
                windowID: SDL_WindowID(1),
                which: SDL_TOUCH_MOUSEID,
                button: 1,
                down: true,
                x: 160.,
                y: 120.,
                ..Default::default()
            },
        };
        a.event(&event, SDL_WindowID(1), [800., 600.]);
        assert!(a.history.active.is_none());
        finger(&mut a, SDL_EVENT_FINGER_UP, 1, 1, 0.4, 0.4);
        assert_eq!(a.history.strokes().len(), 1);
    }
    #[test]
    fn disabled_or_passthrough_touch_cannot_draw() {
        let mut a = app();
        a.touch_enabled = false;
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 1, 0.2, 0.2);
        a.touch_enabled = true;
        a.pass = true;
        finger(&mut a, SDL_EVENT_FINGER_DOWN, 1, 2, 0.2, 0.2);
        assert!(a.input.touches.is_empty() && a.history.strokes().is_empty());
    }
}
