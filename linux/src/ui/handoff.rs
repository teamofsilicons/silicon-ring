//! "Continue your call with Alice here?": another of the person's devices asks this one to take
//! the call it is on.

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;

use crate::app::App;

const TAKE: &str = "take";
const NOT_NOW: &str = "not-now";

/// The question while the offer stands.
pub struct OfferDialog {
    dialog: adw::AlertDialog,
    /// Cleared once it is answered or taken away, so only the person closing it (Esc) counts as
    /// "Not now".
    open: Rc<Cell<bool>>,
    presented: Cell<bool>,
}

impl OfferDialog {
    pub fn new(ringid: &str, title: &str, from: &str) -> OfferDialog {
        let dialog = adw::AlertDialog::new(Some(title), Some(from));
        dialog.add_responses(&[(NOT_NOW, "Not now"), (TAKE, "Take call")]);
        dialog.set_response_appearance(TAKE, adw::ResponseAppearance::Suggested);
        dialog.set_close_response(NOT_NOW);
        // No default: the question can appear while someone types, and a stray Enter must not
        // bring the call, with its microphone, here.
        let open = Rc::new(Cell::new(true));
        let answered = open.clone();
        let ringid = ringid.to_string();
        dialog.connect_response(None, move |_, response| {
            if !answered.replace(false) {
                return;
            }
            if response == TAKE {
                App::get().take_call(&ringid);
            } else {
                App::get().refuse_handoff(&ringid);
            }
        });
        OfferDialog {
            dialog,
            open,
            presented: Cell::new(false),
        }
    }

    /// Asks on `parent`, once. It has to be visible: a dialog put on a hidden window cannot be
    /// taken away again.
    pub fn present(&self, parent: &impl IsA<gtk::Widget>) {
        if !self.presented.replace(true) {
            self.dialog.present(Some(parent));
        }
    }

    /// Takes it away without counting as an answer.
    pub fn close(&self) {
        if self.open.replace(false) {
            self.dialog.force_close();
        }
    }
}
