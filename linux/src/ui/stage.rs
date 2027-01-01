//! A call with a camera on or a screen shared: the others in tiles (whoever shows nothing as their
//! avatar), and this computer's own camera in a corner. While somebody shares their screen it takes
//! most of the room, with the others in a strip below.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::{gdk, glib};
use ring_core::video::Frame;
use ring_proto::Account;

use crate::frames;
use crate::ui::widgets;

/// Space between tiles.
const GAP: i32 = 10;
/// The self view, on its longer and shorter side.
const SELF_LONG: i32 = 192;
const SELF_SHORT: i32 = 108;
/// Room under what lies at the bottom of the stage, for the names on the tiles.
const NAME_ROOM: i32 = 44;
/// Up to this many tiles share the space; more scroll.
const SHARED: usize = 4;
/// Below a shared screen: how narrow the others' tiles get before they take another row, and
/// between which heights they are a fifth of the stage.
const STRIP_WIDTH: i32 = 112;
const STRIP_HEIGHT: (i32, i32) = (72, 132);
/// A shared screen is never lower than this. The stage scrolls first.
const SCREEN_HEIGHT: i32 = 160;

mod imp {
    use super::*;

    /// Tiles in a grid: one fills the space, two to four share it, more keep their shape and
    /// make the grid taller than the window. With a shared screen, which comes first, the others
    /// are a strip below it.
    #[derive(Default)]
    pub struct TileLayout {
        pub screen: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for TileLayout {
        const NAME: &'static str = "RingTileLayout";
        type Type = super::TileLayout;
        type ParentType = gtk::LayoutManager;
    }

    impl ObjectImpl for TileLayout {}

    impl LayoutManagerImpl for TileLayout {
        fn request_mode(&self, _widget: &gtk::Widget) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::HeightForWidth
        }

        fn measure(
            &self,
            widget: &gtk::Widget,
            orientation: gtk::Orientation,
            for_size: i32,
        ) -> (i32, i32, i32, i32) {
            let tiles = tiles(widget);
            let smallest = |orientation, for_size| {
                tiles
                    .iter()
                    .map(|tile| tile.measure(orientation, for_size).0)
                    .max()
                    .unwrap_or(0)
            };
            if orientation == gtk::Orientation::Horizontal {
                // Tiles crop and scroll, so the window never has to grow for them.
                let width = smallest(orientation, -1);
                return (width, width, -1, -1);
            }
            if let Some((_, strip)) = self.strip(&tiles) {
                let least = least(strip, for_size);
                let (_, rows) = strip_grid(for_size, strip.len(), least.0);
                let total = SCREEN_HEIGHT + rows * (GAP + least.1);
                return (total, total, -1, -1);
            }
            let columns = columns(tiles.len(), for_size);
            let rows = tiles.len().div_ceil(columns) as i32;
            let width = tile_side(for_size, columns);
            let mut height = smallest(orientation, width);
            if tiles.len() > SHARED {
                height = height.max(width * 9 / 16);
            }
            let total = rows * height + (rows - 1).max(0) * GAP;
            (total, total, -1, -1)
        }

        fn allocate(&self, widget: &gtk::Widget, width: i32, height: i32, _baseline: i32) {
            let tiles = tiles(widget);
            if let Some((screen, strip)) = self.strip(&tiles) {
                let least = least(strip, width);
                let (columns, rows) = strip_grid(width, strip.len(), least.0);
                let tile_height = strip_height(height, rows, least.1);
                let top = height - rows * (GAP + tile_height);
                place(screen, 0, 0, width, top);
                let size = (tile_side(width, columns), tile_height);
                fill(strip, width, top + GAP, columns, size);
                return;
            }
            let columns = columns(tiles.len(), width);
            let rows = tiles.len().div_ceil(columns);
            let size = (tile_side(width, columns), tile_side(height, rows.max(1)));
            fill(&tiles, width, 0, columns, size);
        }
    }

    impl TileLayout {
        /// The shared screen and the others, while there is both.
        fn strip<'a>(
            &self,
            tiles: &'a [gtk::Widget],
        ) -> Option<(&'a gtk::Widget, &'a [gtk::Widget])> {
            let (screen, others) = tiles.split_first()?;
            (self.screen.get() && !others.is_empty()).then_some((screen, others))
        }
    }

    /// The least width and height any of `tiles` takes, for tiles as wide as a strip has them.
    fn least(tiles: &[gtk::Widget], width: i32) -> (i32, i32) {
        let most = |orientation, for_size| {
            tiles
                .iter()
                .map(|tile| tile.measure(orientation, for_size).0)
                .max()
                .unwrap_or(0)
        };
        let wide = most(gtk::Orientation::Horizontal, -1).max(STRIP_WIDTH);
        let (columns, _) = strip_grid(width, tiles.len(), wide);
        let high = most(
            gtk::Orientation::Vertical,
            tile_side(width, columns).max(wide),
        );
        (wide, high.max(STRIP_HEIGHT.0))
    }

    /// Rows of tiles of one size from `top` down. A last row that is not full sits in the middle.
    fn fill(
        tiles: &[gtk::Widget],
        width: i32,
        top: i32,
        columns: usize,
        (tile_width, tile_height): (i32, i32),
    ) {
        for (row, line) in tiles.chunks(columns).enumerate() {
            let used = line.len() as i32 * (tile_width + GAP) - GAP;
            let start = (width - used) / 2;
            for (column, tile) in line.iter().enumerate() {
                place(
                    tile,
                    start + column as i32 * (tile_width + GAP),
                    top + row as i32 * (tile_height + GAP),
                    tile_width,
                    tile_height,
                );
            }
        }
    }

    /// Gives a tile its place, and never less than it needs.
    fn place(tile: &gtk::Widget, x: i32, y: i32, width: i32, height: i32) {
        let (least_width, ..) = tile.measure(gtk::Orientation::Horizontal, -1);
        let width = width.max(least_width);
        let (least_height, ..) = tile.measure(gtk::Orientation::Vertical, width);
        let place = gdk::Rectangle::new(x, y, width, height.max(least_height));
        tile.size_allocate(&place, -1);
    }

    fn tiles(widget: &gtk::Widget) -> Vec<gtk::Widget> {
        let mut tiles = Vec::new();
        let mut child = widget.first_child();
        while let Some(tile) = child {
            child = tile.next_sibling();
            if tile.should_layout() {
                tiles.push(tile);
            }
        }
        tiles
    }

    /// Two people sit side by side while there is room for it, else one above the other.
    fn columns(tiles: usize, width: i32) -> usize {
        match tiles {
            0 | 1 => 1,
            2 if width >= 560 => 2,
            2 => 1,
            3 | 4 => 2,
            _ => (width / 280).clamp(2, 4) as usize,
        }
    }

    /// Columns and rows of the strip below a shared screen, for `tiles` no narrower than `least`.
    pub(super) fn strip_grid(width: i32, tiles: usize, least: i32) -> (usize, i32) {
        let fit = (width.max(0) + GAP) / (least.max(1) + GAP);
        let columns = (fit as usize).clamp(1, tiles.max(1));
        (columns, tiles.div_ceil(columns) as i32)
    }

    /// The height of each row of the strip: a fifth of the stage, less when many rows would take
    /// more than two fifths of it, and never less than the tiles need.
    pub(super) fn strip_height(height: i32, rows: i32, least: i32) -> i32 {
        let fair = (height * 2 / 5) / rows.max(1) - GAP;
        (height / 5)
            .clamp(STRIP_HEIGHT.0, STRIP_HEIGHT.1)
            .min(fair)
            .max(least)
    }

    fn tile_side(whole: i32, parts: usize) -> i32 {
        let parts = parts as i32;
        if whole < 0 {
            return -1;
        }
        ((whole - (parts - 1) * GAP) / parts).max(0)
    }
}

glib::wrapper! {
    pub struct TileLayout(ObjectSubclass<imp::TileLayout>) @extends gtk::LayoutManager;
}

impl TileLayout {
    /// Whether the first tile is a shared screen.
    fn set_screen(&self, screen: bool) {
        if self.imp().screen.replace(screen) != screen {
            self.layout_changed();
        }
    }
}

/// A picture that takes the space it is given and never asks for more.
fn picture() -> gtk::Picture {
    gtk::Picture::builder()
        .can_shrink(true)
        .content_fit(gtk::ContentFit::Cover)
        .hexpand(true)
        .vexpand(true)
        .build()
}

/// One other person on the call.
struct Tile {
    uuid: String,
    name: String,
    root: gtk::Overlay,
    face: gtk::Box,
    picture: gtk::Picture,
    muted: gtk::Image,
    camera: Cell<bool>,
    /// The picture is their screen.
    screen: Cell<bool>,
}

impl Tile {
    fn new(account: &Account) -> Tile {
        let (face, _) = widgets::ringed_avatar(account, 88);
        let picture = picture();
        picture.set_visible(false);

        let name = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        name.add_css_class("tile-name");
        name.set_halign(gtk::Align::Start);
        name.set_valign(gtk::Align::End);
        let muted = gtk::Image::from_icon_name("microphone-disabled-symbolic");
        muted.set_pixel_size(14);
        muted.set_visible(false);
        name.append(&muted);
        let label = gtk::Label::builder()
            .label(account.label())
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        name.append(&label);
        if let Some(badge) = widgets::kind_badge(account) {
            name.append(&badge);
        }

        let centre = gtk::Box::new(gtk::Orientation::Vertical, 0);
        centre.append(&face);
        face.set_vexpand(true);
        let root = gtk::Overlay::builder().child(&centre).build();
        root.add_overlay(&picture);
        root.add_overlay(&name);
        root.add_css_class("tile");
        root.set_overflow(gtk::Overflow::Hidden);
        Tile {
            uuid: account.uuid.clone(),
            name: account.label().to_string(),
            root,
            face,
            picture,
            muted,
            camera: Cell::new(false),
            screen: Cell::new(false),
        }
    }

    /// What they show: nothing, their camera (false) or their screen (true). The avatar stays until
    /// the first picture, and is back once nothing shows.
    fn set_camera(&self, shows: Option<bool>) {
        if let Some(screen) = shows {
            self.screen.set(screen);
            let what = if screen { "screen" } else { "camera" };
            self.picture
                .set_alternative_text(Some(&format!("{}\u{2019}s {what}", self.name)));
            self.fit();
        }
        if self.camera.replace(shows.is_some()) && shows.is_none() {
            self.picture.set_visible(false);
            self.picture.set_paintable(None::<&gdk::Paintable>);
            self.root.remove_css_class("camera");
        }
    }

    /// A phone held upright shows whole instead of losing its top and bottom, and a screen always
    /// does: it is there to be read.
    fn fit(&self) {
        let upright = self
            .picture
            .paintable()
            .is_some_and(|picture| picture.intrinsic_height() > picture.intrinsic_width());
        self.picture
            .set_content_fit(if upright || self.screen.get() {
                gtk::ContentFit::Contain
            } else {
                gtk::ContentFit::Cover
            });
    }

    fn draw(&self, frame: Frame) {
        if !self.camera.get() {
            return;
        }
        self.picture.set_paintable(Some(&frames::texture(frame)));
        self.fit();
        if !self.picture.get_visible() {
            self.picture.set_visible(true);
            self.root.add_css_class("camera");
        }
    }
}

struct Inner {
    root: gtk::Overlay,
    grid: gtk::Box,
    layout: TileLayout,
    tiles: RefCell<Vec<Tile>>,
    /// Who the grid has first, because they share their screen.
    first: RefCell<Option<String>>,
}

#[derive(Clone)]
pub struct Stage(Rc<Inner>);

impl Stage {
    pub fn new() -> Stage {
        let layout = glib::Object::new::<TileLayout>();
        let grid = gtk::Box::builder().layout_manager(&layout).build();
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .hexpand(true)
            .vexpand(true)
            .child(&grid)
            .build();
        let root = gtk::Overlay::builder().child(&scroller).build();
        Stage(Rc::new(Inner {
            root,
            grid,
            layout,
            tiles: RefCell::default(),
            first: RefCell::default(),
        }))
    }

    pub fn root(&self) -> &gtk::Overlay {
        &self.0.root
    }

    /// Everyone else on the call, and whether they are still being rung. Tiles of people who
    /// stay are kept, with their pictures.
    pub fn set_people(&self, people: &[(Account, bool)]) {
        let mut tiles = self.0.tiles.borrow_mut();
        let same = tiles.len() == people.len()
            && tiles
                .iter()
                .zip(people)
                .all(|(tile, (account, _))| tile.uuid == account.uuid);
        if !same {
            while let Some(child) = self.0.grid.first_child() {
                self.0.grid.remove(&child);
            }
            let mut before = std::mem::take(&mut *tiles);
            for (account, _) in people {
                let tile = match before.iter().position(|tile| tile.uuid == account.uuid) {
                    Some(index) => before.swap_remove(index),
                    None => Tile::new(account),
                };
                self.0.grid.append(&tile.root);
                tiles.push(tile);
            }
            self.0.first.replace(None);
            self.0.layout.set_screen(false);
        }
        for (tile, (_, ringing)) in tiles.iter().zip(people) {
            if *ringing {
                tile.face.add_css_class("ringing");
            } else {
                tile.face.remove_css_class("ringing");
            }
        }
    }

    /// Whose cameras are on, by account, and whether it is their screen that shows.
    pub fn set_cameras(&self, on: &HashMap<String, bool>) {
        let tiles = self.0.tiles.borrow();
        for tile in tiles.iter() {
            tile.set_camera(on.get(&tile.uuid).copied());
        }
        // Whoever shares their screen comes first. When two do, the one who was first stays it.
        let shares = |uuid: &String| on.get(uuid) == Some(&true);
        let first = (self.0.first.borrow().clone())
            .filter(shares)
            .or_else(|| tiles.iter().map(|tile| tile.uuid.clone()).find(shares));
        if *self.0.first.borrow() == first {
            return;
        }
        let mut before: Option<&gtk::Overlay> = None;
        let (screen, others): (Vec<&Tile>, Vec<&Tile>) = tiles
            .iter()
            .partition(|tile| first.as_ref() == Some(&tile.uuid));
        for tile in screen.into_iter().chain(others) {
            self.0.grid.reorder_child_after(&tile.root, before);
            before = Some(&tile.root);
        }
        self.0.layout.set_screen(first.is_some());
        self.0.first.replace(first);
    }

    pub fn draw(&self, uuid: &str, frame: Frame) {
        if let Some(tile) = self.0.tiles.borrow().iter().find(|tile| tile.uuid == uuid) {
            tile.draw(frame);
        }
    }

    pub fn set_speaking(&self, speaking: &[String]) {
        for tile in self.0.tiles.borrow().iter() {
            if speaking.contains(&tile.uuid) {
                tile.root.add_css_class("speaking");
            } else {
                tile.root.remove_css_class("speaking");
            }
        }
    }

    pub fn set_muted(&self, uuid: &str, muted: bool) {
        if let Some(tile) = self.0.tiles.borrow().iter().find(|tile| tile.uuid == uuid) {
            tile.muted.set_visible(muted);
        }
    }
}

/// This computer's own camera, mirrored, in a corner of whatever it lies over. Dropped
/// somewhere else, it goes to the nearest corner.
#[derive(Clone)]
pub struct SelfView {
    root: gtk::Overlay,
    frame: gtk::Box,
    picture: gtk::Picture,
    /// The overlay it lies over now.
    host: Rc<RefCell<Option<gtk::Overlay>>>,
}

impl SelfView {
    pub fn new() -> SelfView {
        // The box gives the size: the picture lies over it, so its own size does not count.
        let frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
        frame.set_size_request(SELF_LONG, SELF_SHORT);
        let picture = picture();
        picture.set_alternative_text(Some("Your camera"));
        let root = gtk::Overlay::builder().child(&frame).build();
        root.add_overlay(&picture);
        root.add_css_class("self-view");
        root.set_overflow(gtk::Overflow::Hidden);
        root.set_halign(gtk::Align::End);
        root.set_valign(gtk::Align::Start);
        for set in [
            gtk::Overlay::set_margin_top,
            gtk::Overlay::set_margin_bottom,
            gtk::Overlay::set_margin_start,
            gtk::Overlay::set_margin_end,
        ] {
            set(&root, 12);
        }
        root.set_margin_bottom(NAME_ROOM);
        root.set_tooltip_text(Some("Your camera. Drag it to another corner."));
        root.set_visible(false);

        let drag = gtk::GestureDrag::new();
        drag.connect_drag_end(|gesture, x, y| {
            // A click also ends here.
            if x.hypot(y) < 24.0 {
                return;
            }
            let Some(root) = gesture.widget() else { return };
            let (Some(host), Some((from_x, from_y))) = (root.parent(), gesture.start_point())
            else {
                return;
            };
            let dropped = gtk::graphene::Point::new((from_x + x) as f32, (from_y + y) as f32);
            let Some(dropped) = root.compute_point(&host, &dropped) else {
                return;
            };
            let nearest = |at: f32, length: i32| {
                if at < length as f32 / 2.0 {
                    gtk::Align::Start
                } else {
                    gtk::Align::End
                }
            };
            root.set_halign(nearest(dropped.x(), host.width()));
            root.set_valign(nearest(dropped.y(), host.height()));
        });
        root.add_controller(drag);
        SelfView {
            root,
            frame,
            picture,
            host: Rc::default(),
        }
    }

    /// Lays it over `host`, taking it from where it was.
    pub fn lie_over(&self, host: &gtk::Overlay) {
        if self.host.borrow().as_ref() == Some(host) {
            return;
        }
        if let Some(before) = self.host.replace(Some(host.clone())) {
            before.remove_overlay(&self.root);
        }
        host.add_overlay(&self.root);
    }

    pub fn draw(&self, frame: Frame) {
        let (width, height) = if frame.height > frame.width {
            (SELF_SHORT, SELF_LONG)
        } else {
            (SELF_LONG, SELF_SHORT)
        };
        self.frame.set_size_request(width, height);
        self.picture.set_paintable(Some(&frames::texture(frame)));
        self.root.set_visible(true);
    }

    /// The camera is off, or not giving pictures yet.
    pub fn clear(&self) {
        self.root.set_visible(false);
        self.picture.set_paintable(None::<&gdk::Paintable>);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_others_are_a_strip_below_a_shared_screen() {
        // As many columns as fit, and no more than there are people.
        assert_eq!(imp::strip_grid(900, 3, 112), (3, 1));
        assert_eq!(imp::strip_grid(360, 5, 112), (3, 2));
        assert_eq!(imp::strip_grid(50, 2, 112), (1, 2));
        // A fifth of the stage, within bounds.
        assert_eq!(imp::strip_height(600, 1, 72), 120);
        assert_eq!(imp::strip_height(2000, 1, 72), 132);
        // Two fifths are the most the strip takes, unless its tiles need more.
        assert_eq!(imp::strip_height(600, 2, 72), 110);
        assert_eq!(imp::strip_height(300, 3, 100), 100);
    }
}
