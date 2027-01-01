//! A call with a camera on or a screen shared: the others in tiles (whoever shows nothing as their
//! avatar), and this computer's own camera in a corner.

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

mod imp {
    use super::*;

    /// Tiles in a grid: one fills the space, two to four share it, more keep their shape and
    /// make the grid taller than the window.
    #[derive(Default)]
    pub struct TileLayout;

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
            let columns = columns(tiles.len(), width);
            let rows = tiles.len().div_ceil(columns);
            let tile_width = tile_side(width, columns);
            let tile_height = tile_side(height, rows.max(1));
            for (row, line) in tiles.chunks(columns).enumerate() {
                // A last row that is not full sits in the middle.
                let used = line.len() as i32 * (tile_width + GAP) - GAP;
                let start = (width - used) / 2;
                for (column, tile) in line.iter().enumerate() {
                    let (least_width, ..) = tile.measure(gtk::Orientation::Horizontal, -1);
                    let tile_width = tile_width.max(least_width);
                    let (least_height, ..) = tile.measure(gtk::Orientation::Vertical, tile_width);
                    tile.size_allocate(
                        &gdk::Rectangle::new(
                            start + column as i32 * (tile_width + GAP),
                            row as i32 * (tile_height + GAP),
                            tile_width,
                            tile_height.max(least_height),
                        ),
                        -1,
                    );
                }
            }
        }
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
    tiles: RefCell<Vec<Tile>>,
}

#[derive(Clone)]
pub struct Stage(Rc<Inner>);

impl Stage {
    pub fn new() -> Stage {
        let grid = gtk::Box::builder()
            .layout_manager(&glib::Object::new::<TileLayout>())
            .build();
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
            tiles: RefCell::default(),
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
        for tile in self.0.tiles.borrow().iter() {
            tile.set_camera(on.get(&tile.uuid).copied());
        }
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
