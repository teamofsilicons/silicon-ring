//! "Share your whole screen?", on X11 desktops that have no dialog of their own for it: the person
//! sees what goes out before it does, and picks the monitor when there are several.

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::gdk;

use crate::screen::Area;

/// Whether this is an X11 session. In a Wayland one an X11 window only sees other X11 windows.
pub fn on_x11() -> bool {
    gdk::Display::default().is_some_and(|display| display.is::<gdk_x11::X11Display>())
        && std::env::var_os("WAYLAND_DISPLAY").is_none()
}

/// The monitor to share, or `None` when the person decides against it.
pub async fn ask(window: &adw::ApplicationWindow) -> Option<Area> {
    let monitors = monitors();
    // The one Ring is on, unless they choose another.
    let mine = window
        .surface()
        .and_then(|surface| gdk::Display::default()?.monitor_at_surface(&surface));
    let index = monitors
        .iter()
        .position(|monitor| Some(monitor) == mine.as_ref())
        .unwrap_or(0);
    let dialog = adw::AlertDialog::new(
        Some("Share your whole screen?"),
        Some(
            "Everyone on the call sees everything on it, also your other windows and notifications.",
        ),
    );
    dialog.add_responses(&[("cancel", "Cancel"), ("share", "Share screen")]);
    dialog.set_response_appearance("share", adw::ResponseAppearance::Suggested);
    dialog.set_close_response("cancel");
    let chosen = Rc::new(Cell::new(index));
    if monitors.len() > 1 {
        let list = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let mut group: Option<gtk::CheckButton> = None;
        for (number, monitor) in monitors.iter().enumerate() {
            let check = gtk::CheckButton::with_label(&name(number, monitor));
            check.set_group(group.as_ref());
            check.set_active(number == index);
            let chosen = chosen.clone();
            check.connect_toggled(move |button| {
                if button.is_active() {
                    chosen.set(number);
                }
            });
            list.append(&check);
            group.get_or_insert(check);
        }
        dialog.set_extra_child(Some(&list));
    }
    if dialog.choose_future(Some(window)).await != "share" {
        return None;
    }
    monitors.get(chosen.get()).map(area)
}

fn monitors() -> Vec<gdk::Monitor> {
    gdk::Display::default()
        .map(|display| {
            display
                .monitors()
                .iter::<gdk::Monitor>()
                .filter_map(Result::ok)
                .collect()
        })
        .unwrap_or_default()
}

fn name(number: usize, monitor: &gdk::Monitor) -> String {
    let what = [monitor.model(), monitor.connector()]
        .into_iter()
        .flatten()
        .map(|name| name.trim().to_string())
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| format!("Screen {}", number + 1));
    let area = area(monitor);
    format!("{what} \u{b7} {} \u{d7} {}", area.width, area.height)
}

/// Where the monitor is on the X11 screen. GDK counts in its own pixels, X11 in the screen's.
fn area(monitor: &gdk::Monitor) -> Area {
    let (geometry, scale) = (monitor.geometry(), monitor.scale_factor());
    let pixels = |length: i32| (length * scale).max(0) as u32;
    Area {
        x: pixels(geometry.x()),
        y: pixels(geometry.y()),
        width: pixels(geometry.width()),
        height: pixels(geometry.height()),
    }
}
