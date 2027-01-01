//! The layer-shell window: widget tree, stylesheet, key handling, and the
//! glue between the result rows and the ranking.

use crate::apps::{Catalog, LaunchEnv};
use crate::blur;
use crate::config::{self, Colors, Config};
use crate::rank;
use crate::timing;
use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use std::cell::Cell;
use std::rc::Rc;

const NAMESPACE: &str = "launchr";
const STYLE: &str = include_str!("style.css");

/// Shown for anything without an icon of its own.
const FALLBACK_ICON: &str = "application-x-executable";

/// Rows Page Up and Page Down move the highlight by.
const PAGE: i32 = 5;

/// One output's blurred screenshot, tagged with the connector it came from.
pub struct Backdrop {
    connector: Option<String>,
    texture: gdk::MemoryTexture,
}

impl Backdrop {
    pub fn new(connector: Option<String>, image: blur::Image) -> Self {
        let stride = image.width as usize * 3;
        let texture = gdk::MemoryTexture::new(
            image.width as i32,
            image.height as i32,
            gdk::MemoryFormat::R8g8b8,
            // Handed over rather than copied: the pixels are not needed again.
            &glib::Bytes::from_owned(image.rgb),
            stride,
        );
        Self { connector, texture }
    }
}

/// Fills in `style.css`'s color and size placeholders. Plain string
/// substitution rather than GTK's `@define-color` cascade, so the result is
/// ordinary CSS regardless of provider load order.
fn render_style(colors: &Colors, font_size: u32, dim: f64) -> String {
    // Keeps the original theme's ratio between the search entry and a result
    // row's name (39px / 21px) at any font size.
    let entry_size = font_size + 18;
    STYLE
        .replace("__BG_RGB__", &config::rgb_triplet(&colors.background))
        .replace("__PANEL_RGB__", &config::rgb_triplet(&colors.panel))
        .replace("__FOREGROUND__", &colors.foreground)
        .replace("__SELECTION_RGB__", &config::rgb_triplet(&colors.selection))
        .replace("__SELECTION__", &colors.selection)
        .replace("__ACCENT__", &colors.accent)
        .replace("__MUTED__", &colors.muted)
        .replace("__ENTRY_SIZE__", &entry_size.to_string())
        .replace("__NAME_SIZE__", &font_size.to_string())
        .replace("__DIM__", &dim.to_string())
}

pub fn load_css(config: &Config) {
    let Some(display) = gdk::Display::default() else { return };
    // Above PRIORITY_USER, not PRIORITY_APPLICATION: a user GTK theme in
    // ~/.config/gtk-4.0/gtk.css sits at 800 and would otherwise repaint the
    // list and its selection in the theme's own colours.
    //
    // One provider, not two: the dim used to arrive as a second provider
    // layered on top, and every provider added to a display invalidates the
    // whole style cascade again. It is a token in the template instead.
    let provider = gtk::CssProvider::new();
    provider.load_from_string(&render_style(&config.colors, config.font_size, config.dim));
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_USER + 1,
    );
}

/// One result row. The widgets are built once and refilled as the query
/// changes, so a keystroke costs a label and an icon update instead of tearing
/// down and rebuilding the whole list.
struct Row {
    row: gtk::ListBoxRow,
    icon: gtk::Image,
    name: gtk::Label,
    /// Index into `Catalog::entries` currently displayed, or `None` while the
    /// row is hidden. Entry indices are fixed for the life of the process, so
    /// this is enough to skip a refill — and the icon lookup inside it — for a
    /// row a keystroke did not move.
    shown: Cell<Option<usize>>,
}

impl Row {
    fn new() -> Self {
        // Never empty, so an unfilled row measures the same as a filled one —
        // see `Launcher::reserve_full_height`.
        let icon = gtk::Image::from_icon_name(FALLBACK_ICON);
        icon.set_pixel_size(40);
        // `max_width_chars(1)` lets the label shrink below its natural size,
        // which is what makes ellipsizing actually kick in inside a fixed
        // width panel.
        let name = gtk::Label::builder()
            .css_classes(["name"])
            .xalign(0.0)
            .hexpand(true)
            .halign(gtk::Align::Fill)
            .max_width_chars(1)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();

        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(14)
            .css_classes(["row-body"])
            .build();
        body.append(&icon);
        body.append(&name);

        let row = gtk::ListBoxRow::builder().child(&body).css_classes(["result"]).build();
        Row { row, icon, name, shown: Cell::new(None) }
    }

    /// Display entry `index` of `catalog`. Nothing outside these two methods
    /// sets `shown`, so it cannot drift out of step with what the widgets are
    /// holding.
    fn show(&self, index: usize, catalog: &Catalog) {
        // Narrowing a query usually leaves the top rows where they were, and
        // the icon lookup below is the expensive half of this method.
        if self.shown.replace(Some(index)) != Some(index) {
            self.name.set_label(&catalog.entries[index].name);
            match catalog.targets[index].icon() {
                Some(icon) => self.icon.set_from_gicon(&icon),
                None => self.icon.set_icon_name(Some(FALLBACK_ICON)),
            }
        }
        self.row.set_visible(true);
    }

    fn hide(&self) {
        self.shown.set(None);
        self.row.set_visible(false);
    }
}

/// The result list and what it launches: a fixed set of rows, one per
/// displayable line. Rows beyond the current result count are hidden rather
/// than removed, which keeps a row's index in `list` and its position in
/// `rows` the same number. Which row is highlighted is the list's selection,
/// and nothing else keeps a copy of it.
struct Launcher {
    window: gtk::Window,
    list: gtk::ListBox,
    rows: Vec<Row>,
    catalog: Catalog,
    env: LaunchEnv,
}

impl Launcher {
    fn new(window: gtk::Window, lines: usize, catalog: Catalog, env: LaunchEnv) -> Self {
        let list = gtk::ListBox::builder()
            .css_classes(["results"])
            .selection_mode(gtk::SelectionMode::Browse)
            .show_separators(false)
            .activate_on_single_click(true)
            .build();
        let rows: Vec<Row> = (0..lines).map(|_| Row::new()).collect();
        for row in &rows {
            list.append(&row.row);
        }
        Launcher { window, list, rows, catalog, env }
    }

    /// Rank for `query` and refill the rows, highlighting the first. `rows` was
    /// built with one row per displayable line, so it is the row count as well
    /// as the widgets — there is no separate `lines` to fall out of step with
    /// it.
    fn refresh(&self, query: &str) {
        let shown = rank::rank(&self.catalog.entries, query, self.rows.len());
        for (position, row) in self.rows.iter().enumerate() {
            match shown.get(position) {
                Some(&index) => row.show(index, &self.catalog),
                None => row.hide(),
            }
        }
        self.list.select_row(self.rows.first().filter(|_| !shown.is_empty()).map(|row| &row.row));
    }

    fn move_selection(&self, step: Step) {
        let Some(selected) = self.list.selected_row() else { return };
        let len = self.rows.iter().filter(|row| row.shown.get().is_some()).count();
        if let Some(next) = step.from(selected.index() as usize, len) {
            self.list.select_row(Some(&self.rows[next].row));
        }
    }

    /// Hold the height of a full result list whatever is actually in it, so
    /// the panel keeps its size and the input stays put instead of drifting up
    /// the screen as a query narrows things down. Measured from a real row so
    /// it follows the stylesheet rather than a number repeated here — and
    /// before the first `refresh`, which may hide every row, and a hidden
    /// widget measures as nothing.
    fn reserve_full_height(&self) {
        if let Some(first) = self.rows.first() {
            let (_, natural, _, _) = first.row.measure(gtk::Orientation::Vertical, -1);
            if natural > 0 {
                self.list.set_height_request(natural * self.rows.len() as i32);
            }
        }
    }

    fn activate_selected(&self) {
        if let Some(row) = self.list.selected_row() {
            self.activate(&row);
        }
    }

    /// Launch the entry `row` is showing and record the hit.
    fn activate(&self, row: &gtk::ListBoxRow) {
        let Some(index) = self.rows[row.index() as usize].shown.get() else { return };

        let display = WidgetExt::display(&self.window);
        let launched = self.catalog.targets[index]
            .launch(&self.env, display.app_launch_context().upcast_ref())
            .inspect_err(|message| eprintln!("launchr: failed to launch {message}"))
            .is_ok();
        // Close first: recording the launch flushes the store to disk, and there
        // is no reason for the launcher to stay on screen while that happens.
        // Closing only queues the surface's destruction, though, and nothing
        // would send it to the compositor before the main loop runs again — after
        // the flushes — so it is pushed out here, which also hands the keyboard
        // back for the app that is starting.
        self.window.close();
        display.flush();
        if launched {
            self.catalog.usage.borrow_mut().record(&self.catalog.entries[index].id);
        }
    }
}

/// A move of the highlight through the result list.
#[derive(Clone, Copy)]
enum Step {
    /// One row, wrapping around at either end, like fuzzel does.
    Row(i32),
    /// A jump of several rows, which stops at the ends instead: wrapping
    /// would land a "page down" somewhere above where it started.
    Page(i32),
}

impl Step {
    /// The position this step leads to from `current` in a list of `len`
    /// rows, or `None` for an empty list.
    fn from(self, current: usize, len: usize) -> Option<usize> {
        let last = len.checked_sub(1)? as i32;
        let next = match self {
            Step::Row(delta) => (current as i32 + delta).rem_euclid(len as i32),
            Step::Page(delta) => (current as i32 + delta).clamp(0, last),
        };
        Some(next as usize)
    }
}

/// Pick the screenshot of the output the compositor put `window` on. Only
/// known once the surface exists, so this runs on map.
fn match_backdrop(window: &gtk::Window, picture: &gtk::Picture, backdrops: &[Backdrop]) {
    // With more than one output the capture keeps only named shots, so an
    // unnamed one means there was a single output, and its shot is by
    // definition the right one. Everything else is matched, including a lone
    // shot left over from a multi-output capture where the other output
    // failed.
    if backdrops.iter().all(|b| b.connector.is_none()) {
        return;
    }
    // No name from GDK is not the same as no match: without one there is
    // nothing to pair against, so leave the first shot in place rather than
    // blanking a backdrop that may well be correct.
    let display = WidgetExt::display(window);
    let Some(connector) = window
        .surface()
        .and_then(|surface| display.monitor_at_surface(&surface))
        .and_then(|monitor| monitor.connector())
    else {
        return;
    };
    match backdrops.iter().find(|b| b.connector.as_deref() == Some(connector.as_str())) {
        Some(found) => picture.set_paintable(Some(&found.texture)),
        // This output is named and nothing was captured for it. No backdrop
        // beats another monitor's desktop behind the panel.
        None => picture.set_paintable(None::<&gdk::Texture>),
    }
}

/// Mark the end of the first paint. Not a tick callback: ticks run in the
/// frame clock's update phase, before that frame's layout and paint, which are
/// most of what the first frame costs.
fn mark_first_frame(window: &gtk::Window) {
    window.connect_realize(|window| {
        let Some(clock) = window.frame_clock() else { return };
        let painted = Cell::new(false);
        clock.connect_after_paint(move |_| {
            if !painted.replace(true) {
                timing::mark("first frame");
            }
        });
    });
}

/// The fullscreen layer-shell overlay everything else sits in. Closing it —
/// on Escape, on activation, on a click outside the panel — is what quits the
/// launcher: there is no `GtkApplication` to hold the process open, so the
/// main loop ends with the window.
fn overlay_window(main_loop: &glib::MainLoop) -> gtk::Window {
    let window = gtk::Window::builder().css_classes(["launchr"]).build();
    window.connect_close_request({
        let main_loop = main_loop.clone();
        move |_| {
            main_loop.quit();
            glib::Propagation::Proceed
        }
    });

    // Anchored to every edge so the dim/blur covers the whole output.
    window.init_layer_shell();
    window.set_layer(Layer::Overlay);
    window.set_namespace(Some(NAMESPACE));
    window.set_keyboard_mode(KeyboardMode::Exclusive);
    for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
        window.set_anchor(edge, true);
    }
    window.set_exclusive_zone(-1);
    window
}

/// Close `window` on a click anywhere on `area` outside `panel`.
fn dismiss_on_click_outside(window: &gtk::Window, area: &gtk::Box, panel: &gtk::Box) {
    let click = gtk::GestureClick::new();
    click.connect_pressed({
        let window = window.clone();
        let panel = panel.clone();
        move |gesture, _, x, y| {
            let origin = gtk::graphene::Point::new(x as f32, y as f32);
            if let Some(widget) = gesture.widget()
                && let Some(point) = widget.compute_point(&panel, &origin)
            {
                let inside = point.x() >= 0.0
                    && point.y() >= 0.0
                    && point.x() <= panel.width() as f32
                    && point.y() <= panel.height() as f32;
                if !inside {
                    window.close();
                }
            }
        }
    });
    area.add_controller(click);
}

/// The launcher's keys, caught in the capture phase so the entry never sees
/// them: Escape, Enter, and moving the highlight.
fn handle_keys(launcher: &Rc<Launcher>) {
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let launcher = launcher.clone();
        move |_, key, _, modifier| {
            let ctrl = modifier.contains(gdk::ModifierType::CONTROL_MASK);
            // Lowered so Ctrl+N still moves with Caps Lock on.
            match key.to_lower() {
                gdk::Key::Escape => launcher.window.close(),
                gdk::Key::Return | gdk::Key::KP_Enter => launcher.activate_selected(),
                gdk::Key::Down | gdk::Key::Tab => launcher.move_selection(Step::Row(1)),
                gdk::Key::n | gdk::Key::j if ctrl => launcher.move_selection(Step::Row(1)),
                gdk::Key::Up | gdk::Key::ISO_Left_Tab => launcher.move_selection(Step::Row(-1)),
                gdk::Key::p | gdk::Key::k if ctrl => launcher.move_selection(Step::Row(-1)),
                gdk::Key::Page_Down => launcher.move_selection(Step::Page(PAGE)),
                gdk::Key::Page_Up => launcher.move_selection(Step::Page(-PAGE)),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        }
    });
    launcher.window.add_controller(keys);
}

/// The finished window, not on screen yet: all it lacks is its backdrop.
pub struct Overlay {
    window: gtk::Window,
    picture: gtk::Picture,
    entry: gtk::Entry,
}

/// Build the whole window with the results for the starting query already in
/// it. Nothing here maps a surface, so it may run while the screen is still
/// being captured; [`Overlay::present`] may not.
pub fn build(
    main_loop: &glib::MainLoop,
    config: &Config,
    catalog: Catalog,
    env: LaunchEnv,
) -> Overlay {
    let window = overlay_window(main_loop);
    let launcher = Rc::new(Launcher::new(window.clone(), config.lines, catalog, env));

    let entry = gtk::Entry::builder()
        .placeholder_text(&config.placeholder)
        .text(&config.query)
        .css_classes(["search"])
        .has_frame(false)
        .hexpand(true)
        .build();

    let panel = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .css_classes(["panel"])
        .width_request(config.width)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .build();
    panel.append(&entry);
    panel.append(&launcher.list);

    let dim = gtk::Box::builder().css_classes(["dim"]).hexpand(true).vexpand(true).build();
    dim.append(&panel);

    let picture =
        gtk::Picture::builder().content_fit(gtk::ContentFit::Fill).can_shrink(true).build();
    let stack = gtk::Overlay::builder().child(&picture).build();
    stack.add_overlay(&dim);
    window.set_child(Some(&stack));

    dismiss_on_click_outside(&window, &dim, &panel);
    handle_keys(&launcher);
    launcher.list.connect_row_activated({
        let launcher = launcher.clone();
        move |_, row| launcher.activate(row)
    });
    entry.connect_activate({
        let launcher = launcher.clone();
        move |_| launcher.activate_selected()
    });

    launcher.reserve_full_height();
    // Fill the rows for the starting query before wiring up `changed`: the
    // entry already carries `config.query`, so connecting first would have the
    // signal repeat this same pass for nothing.
    launcher.refresh(&config.query);
    entry.connect_changed(move |entry| launcher.refresh(&entry.text()));

    Overlay { window, picture, entry }
}

impl Overlay {
    /// Put the window on screen over its backdrop.
    pub fn present(self, backdrops: Vec<Backdrop>, activation_token: Option<String>) {
        let Overlay { window, picture, entry } = self;
        if let Some(first) = backdrops.first() {
            picture.set_paintable(Some(&first.texture));
        }
        window.connect_map(move |window| match_backdrop(window, &picture, &backdrops));
        // `main` took the token out of the environment before GDK could; this is
        // where GDK would have used it, once the surface exists.
        if let Some(token) = activation_token {
            window.connect_map(move |window| {
                if let Some(toplevel) = window.surface().and_downcast::<gdk::Toplevel>() {
                    toplevel.set_startup_id(&token);
                }
            });
        }

        if timing::enabled() {
            mark_first_frame(&window);
        }
        window.present();
        timing::mark("presented");
        entry.grab_focus();
        entry.set_position(-1);
    }
}

#[cfg(test)]
mod tests {
    use super::Step;

    #[test]
    fn a_row_step_wraps_and_a_page_step_stops_at_the_ends() {
        assert_eq!(Step::Row(1).from(5, 6), Some(0));
        assert_eq!(Step::Row(-1).from(0, 6), Some(5));
        assert_eq!(Step::Page(5).from(1, 6), Some(5));
        assert_eq!(Step::Page(-5).from(3, 6), Some(0));
        assert_eq!(Step::Page(5).from(0, 20), Some(5));
        assert_eq!(Step::Row(1).from(0, 0), None);
        assert_eq!(Step::Page(5).from(0, 0), None);
    }
}
