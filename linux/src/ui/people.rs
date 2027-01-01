//! Who is on the call, or being rung for it, with Remove for those this person may take off it.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use ring_proto::{Account, Call};

use crate::app::App;
use crate::ui::widgets;

/// One person in the list.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Person {
    account: Account,
    ringing: bool,
    removable: bool,
}

struct Inner {
    root: gtk::Box,
    list: gtk::ListBox,
    error: gtk::Label,
    shown: RefCell<Vec<Person>>,
    /// Being taken off right now, by account.
    busy: RefCell<HashSet<String>>,
}

#[derive(Clone)]
pub struct OnCall(Rc<Inner>);

impl OnCall {
    pub fn new() -> OnCall {
        let list = gtk::ListBox::new();
        list.add_css_class("boxed-list");
        list.set_selection_mode(gtk::SelectionMode::None);
        let error = widgets::label("", &["danger-text"]);
        error.set_visible(false);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 12);
        root.append(&heading("On the call"));
        root.append(&list);
        root.append(&error);
        OnCall(Rc::new(Inner {
            root,
            list,
            error,
            shown: RefCell::default(),
            busy: RefCell::default(),
        }))
    }

    pub fn root(&self) -> &gtk::Box {
        &self.0.root
    }

    /// Lists the people on `call` now. A list that says the same already stays as it is, and with
    /// it where the keyboard is.
    pub fn show(&self, call: &Call, me: &str) {
        let removes = App::get().removes_people();
        let on = call.joined().map(|p| (&p.account, false));
        let rung = call.ringing_people().into_iter().map(|a| (a, true));
        let people: Vec<Person> = on
            .chain(rung)
            .filter(|(account, _)| account.uuid != me)
            .map(|(account, ringing)| Person {
                account: account.clone(),
                ringing,
                removable: removes && call.can_remove(&account.uuid, me),
            })
            .collect();
        if *self.0.shown.borrow() != people || self.0.list.first_child().is_none() {
            self.0.shown.replace(people);
            self.fill();
        }
    }

    fn fill(&self) {
        self.0.list.remove_all();
        for person in self.0.shown.borrow().iter() {
            self.0.list.append(&self.row(person));
        }
        if self.0.shown.borrow().is_empty() {
            let row = adw::ActionRow::builder().title("Only you").build();
            row.add_css_class("dim-label");
            self.0.list.append(&row);
        }
    }

    fn row(&self, person: &Person) -> adw::ActionRow {
        let account = &person.account;
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(account.label()))
            .subtitle(if person.ringing {
                "Ringing"
            } else {
                account.id.as_str()
            })
            .build();
        row.add_prefix(&widgets::avatar(account, 36));
        if let Some(badge) = widgets::kind_badge(account) {
            row.add_suffix(&badge);
        }
        if person.removable {
            let (label, tip) = if person.ringing {
                ("Stop", format!("Stop ringing {}", account.label()))
            } else {
                (
                    "Remove",
                    format!("Remove {} from the call", account.label()),
                )
            };
            let button = gtk::Button::with_label(label);
            button.add_css_class("flat");
            button.add_css_class("error");
            button.set_valign(gtk::Align::Center);
            button.set_tooltip_text(Some(&tip));
            button.set_sensitive(!self.0.busy.borrow().contains(&account.uuid));
            let (this, person) = (self.clone(), person.clone());
            button.connect_clicked(move |_| this.take_off(person.clone()));
            row.add_suffix(&button);
        }
        row
    }

    /// Takes somebody off the call. Whoever talks on it is asked about first; ringing just stops.
    fn take_off(&self, person: Person) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            let account = &person.account;
            if !person.ringing && !this.sure(account).await {
                return;
            }
            // Gone meanwhile, by themselves or taken off by somebody else.
            let there = |p: &Person| p.account.uuid == account.uuid;
            if !this.0.shown.borrow().iter().any(there) {
                return;
            }
            this.0.busy.borrow_mut().insert(account.uuid.clone());
            this.fill();
            let removed = App::get().remove(account.uuid.clone()).await;
            this.0.busy.borrow_mut().remove(&account.uuid);
            this.fill();
            let error = removed.err();
            this.0
                .error
                .set_label(&error.as_ref().map(widgets::error_text).unwrap_or_default());
            this.0.error.set_visible(error.is_some());
        });
    }

    async fn sure(&self, account: &Account) -> bool {
        let dialog = adw::AlertDialog::new(
            Some(&format!("Remove {} from the call?", account.label())),
            Some("They can come back only if somebody adds them again."),
        );
        dialog.add_responses(&[("cancel", "Cancel"), ("remove", "Remove")]);
        dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        dialog.choose_future(Some(&self.0.root)).await == "remove"
    }
}

/// A small heading over a part of the dialog.
pub fn heading(text: &str) -> gtk::Label {
    let heading = widgets::pixel(text);
    heading.add_css_class("muted");
    heading.add_css_class("tiny");
    heading
}
