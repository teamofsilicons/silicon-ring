//! Call details: participants, outcome, decline reasons, a timeline in the style of the
//! teamofsilicons.com writings timeline, the recording and, once the call is over, the full
//! transcript.

use adw::prelude::*;
use gtk::glib;
use ring_proto::{
    Account, Call, CallState, EntryKind, InvitationState, Recording, RecordingStatus,
    RecordingStorage, TranscriptEntry,
};

use crate::app::App;
use crate::runtime;
use crate::ui::player::Player;
use crate::ui::widgets;

fn heading(text: &str) -> gtk::Label {
    let label = widgets::pixel(text);
    label.add_css_class("muted");
    label.add_css_class("tiny");
    label.set_margin_top(10);
    label
}

/// Loads a recording into the player, or says where it is: older ones are in the archive, and the
/// button asks for them back.
fn show_recording(
    (player, restore, ringid): &(Player, gtk::Button, String),
    recording: ring_core::Result<Recording>,
) {
    let recording = match recording {
        Ok(recording) => recording,
        Err(err) => {
            player.set_status(&widgets::error_text(&err));
            restore.set_sensitive(true);
            return;
        }
    };
    let archived = recording.storage == Some(RecordingStorage::Archived);
    restore.set_visible(archived);
    restore.set_sensitive(archived);
    match (recording.url, recording.storage) {
        (Some(url), _) => player.load(
            &format!("recording-{ringid}"),
            url,
            recording.mime_type.as_deref(),
            false,
        ),
        (None, Some(RecordingStorage::Archived)) => {
            player.set_status("In the archive. Getting it back can take 12 hours")
        }
        (None, Some(RecordingStorage::Restoring)) => {
            player.set_status(&match &recording.ready_by {
                Some(by) => format!("On its way back, by {}", widgets::format_full(by)),
                None => "On its way back from the archive".into(),
            })
        }
        (None, _) => player.set_status("Processing…"),
    }
}

/// One timeline row: a dot on a hairline rail, the event, and its time.
fn timeline_row(text: &str, when: &str, danger: bool, last: bool) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let rail = gtk::Box::new(gtk::Orientation::Vertical, 0);
    rail.set_size_request(9, -1);
    let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    dot.add_css_class("timeline-dot");
    if danger {
        dot.add_css_class("danger");
    }
    dot.set_halign(gtk::Align::Center);
    dot.set_margin_top(5);
    rail.append(&dot);
    if !last {
        let line = gtk::Box::new(gtk::Orientation::Vertical, 0);
        line.add_css_class("timeline-rail");
        line.set_halign(gtk::Align::Center);
        line.set_vexpand(true);
        line.set_margin_top(4);
        rail.append(&line);
    }
    row.append(&rail);
    let text_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text_box.set_margin_bottom(14);
    text_box.set_hexpand(true);
    text_box.append(&widgets::label(text, &[]));
    let time = widgets::pixel(when);
    time.add_css_class("muted");
    time.add_css_class("tiny");
    text_box.append(&time);
    row.append(&text_box);
    row
}

/// Closes the dialog a button is in, before the screen behind it changes.
fn close_dialog(button: &gtk::Button) {
    if let Some(dialog) = button
        .ancestor(adw::Dialog::static_type())
        .and_then(|w| w.downcast::<adw::Dialog>().ok())
    {
        dialog.close();
    }
}

fn offset_text(entry: &TranscriptEntry) -> String {
    match entry.offset_ms {
        Some(ms) if ms >= 0 => format!("+{}", widgets::format_duration(ms as u64)),
        _ => widgets::local(&entry.at)
            .and_then(|d| d.format("%H:%M:%S").ok())
            .map(|s| s.to_string())
            .unwrap_or_default(),
    }
}

/// How one transcript entry reads: an optional speaker label and the text. Events (joins,
/// declines, …) have no speaker and render as a muted pixel line.
fn describe_entry(entry: &TranscriptEntry, me: &str) -> Option<(Option<String>, String)> {
    let actor = entry
        .actor
        .as_ref()
        .map(|a| {
            if a.uuid == me {
                "You".to_string()
            } else {
                a.label().to_string()
            }
        })
        .unwrap_or_default();
    let text = entry.text.clone().unwrap_or_default();
    let data_str = |key: &str| {
        entry
            .data
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    Some(match entry.kind {
        EntryKind::Speech => (Some(actor), text),
        EntryKind::CallStarted => (None, "Call started".into()),
        EntryKind::Answered => match entry.data.get("after_ms").and_then(|v| v.as_u64()) {
            Some(ms) => (
                None,
                format!("Answered after {}", widgets::format_duration(ms)),
            ),
            None => (None, "Answered".into()),
        },
        EntryKind::Joined => (None, format!("{actor} joined")),
        EntryKind::Left => match entry.removed_by() {
            Some(by) => {
                let were = if actor == "You" { "were" } else { "was" };
                let by = if by.uuid == me { "you" } else { by.label() };
                (None, format!("{actor} {were} removed by {by}"))
            }
            None => (None, format!("{actor} left")),
        },
        EntryKind::Invited => {
            let invitee = entry
                .data
                .get("invitee")
                .and_then(|v| serde_json::from_value::<Account>(v.clone()).ok());
            match invitee {
                Some(invitee) => (None, format!("{actor} invited {}", invitee.label())),
                None => (None, format!("{actor} invited someone")),
            }
        }
        EntryKind::Declined => match data_str("reason").filter(|r| !r.is_empty()) {
            Some(reason) => (None, format!("{actor} declined · {reason}")),
            None => (None, format!("{actor} declined")),
        },
        EntryKind::Missed => (None, format!("{actor} didn't answer")),
        EntryKind::Busy => (None, format!("{actor} was busy")),
        EntryKind::Voicemail => (None, "Voicemail left".into()),
        EntryKind::CallEnded => (None, "Call ended".into()),
        EntryKind::Note => (None, text),
        EntryKind::Delegation | EntryKind::Thinking | EntryKind::Commentary => return None,
    })
}

fn entry_widget(speaker: Option<&str>, text: &str) -> gtk::Box {
    let line = gtk::Box::new(gtk::Orientation::Vertical, 2);
    line.add_css_class("transcript-line");
    let body = gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .selectable(true)
        .build();
    match speaker {
        Some(speaker) => {
            let name = gtk::Label::builder()
                .label(speaker.to_uppercase())
                .xalign(0.0)
                .build();
            name.add_css_class("speaker");
            line.append(&name);
            body.add_css_class("text");
        }
        None => {
            line.add_css_class("event");
            body.set_label(&text.to_uppercase());
        }
    }
    line.append(&body);
    line
}

pub fn present(call: &Call) {
    let app = App::get();
    let me = app.my_uuid();
    let people = widgets::others(call, &me);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
    content.set_margin_top(8);
    content.set_margin_bottom(24);
    content.set_margin_start(20);
    content.set_margin_end(20);

    // Who and how it went.
    let avatars = gtk::Box::new(gtk::Orientation::Horizontal, 16);
    avatars.set_halign(gtk::Align::Center);
    for person in people.iter().take(4) {
        let column = gtk::Box::new(gtk::Orientation::Vertical, 6);
        column.append(&widgets::avatar(
            person,
            if people.len() == 1 { 88 } else { 56 },
        ));
        column.append(&widgets::identity_block(
            person,
            if people.len() == 1 { "medium" } else { "small" },
        ));
        avatars.append(&column);
    }
    content.append(&avatars);
    let join = app.can_join(call);
    let summary = widgets::pixel(&format!(
        "{} · {}",
        if join {
            widgets::GOING_ON.to_string()
        } else {
            widgets::outcome(call, &me)
        },
        widgets::format_full(&call.created_at)
    ));
    summary.add_css_class(if widgets::is_missed(call, &me) {
        "danger-text"
    } else {
        "muted"
    });
    summary.set_halign(gtk::Align::Center);
    content.append(&summary);

    // The call goes on, on another of this account's devices.
    if let Some(device) = app.carried_elsewhere(call) {
        let card = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        card.add_css_class("switch-card");
        let on = widgets::label(&format!("On {}", widgets::device_label(&device)), &[]);
        on.set_hexpand(true);
        card.append(&on);
        let switch = gtk::Button::with_label("Switch to this computer");
        switch.set_valign(gtk::Align::Center);
        let ringid = call.ringid.clone();
        switch.connect_clicked(move |button| {
            close_dialog(button);
            App::get().switch_here(ringid.clone());
        });
        card.append(&switch);
        content.append(&card);
    }

    // Decline reasons are kept in the call log.
    let declines: Vec<String> = call
        .invitations
        .iter()
        .filter(|i| i.state == InvitationState::Declined)
        .map(|i| match i.reason.as_deref().filter(|r| !r.is_empty()) {
            Some(reason) => format!("{} declined: \u{201c}{reason}\u{201d}", i.to.label()),
            None => format!("{} declined without a reason", i.to.label()),
        })
        .collect();
    if !declines.is_empty() {
        content.append(&heading("Declined"));
        for line in declines {
            content.append(&widgets::label(&line, &[]));
        }
    }

    // Recording
    content.append(&heading("Recording"));
    let player = Player::new();
    content.append(player.widget());
    let restore = gtk::Button::builder()
        .label("Get it back")
        .halign(gtk::Align::Start)
        .visible(false)
        .build();
    content.append(&restore);
    match call.recording.status {
        RecordingStatus::None => player.set_status("Not recorded"),
        RecordingStatus::Recording => player.set_status("Recording…"),
        RecordingStatus::Processing => player.set_status("Processing…"),
        RecordingStatus::Failed => player.set_status("The recording failed"),
        RecordingStatus::Ready => {
            player.set_status("Loading…");
            let client = app.client();
            let id = call.ringid.clone();
            let shown = (player.clone(), restore.clone(), call.ringid.clone());
            glib::spawn_future_local(async move {
                show_recording(
                    &shown,
                    runtime::run(async move { client.recording(&id).await }).await,
                );
            });
        }
    }
    {
        let client = app.client();
        let shown = (player.clone(), restore.clone(), call.ringid.clone());
        restore.connect_clicked(move |button| {
            button.set_sensitive(false);
            let (client, id, shown) = (client.clone(), shown.2.clone(), shown.clone());
            glib::spawn_future_local(async move {
                show_recording(
                    &shown,
                    runtime::run(async move { client.restore_recording(&id).await }).await,
                );
            });
        });
    }

    // Timeline and transcript, filled once loaded.
    let timeline_heading = heading("Timeline");
    let timeline = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let transcript_heading = heading("Transcript");
    let transcript = gtk::Box::new(gtk::Orientation::Vertical, 12);
    let loading = gtk::Spinner::builder()
        .spinning(true)
        .halign(gtk::Align::Center)
        .margin_top(12)
        .build();
    content.append(&timeline_heading);
    content.append(&timeline);
    content.append(&transcript_heading);
    content.append(&transcript);
    content.append(&loading);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    if join {
        let join = widgets::join_button(call, &me);
        join.connect_clicked(close_dialog);
        actions.append(&join);
    } else if let Some(first) = people.first().cloned() {
        if let Some(video) = widgets::video_button(&first) {
            let to = first.id.clone();
            video.connect_clicked(move |button| {
                close_dialog(button);
                App::get().start_video_call(to.clone());
            });
            actions.append(&video);
        }
        let call_back = gtk::Button::builder()
            .child(
                &adw::ButtonContent::builder()
                    .icon_name("call-start-symbolic")
                    .label("Call")
                    .build(),
            )
            .tooltip_text(format!("Call {}", first.label()))
            .build();
        call_back.add_css_class("suggested-action");
        actions.append(&call_back);
        call_back.connect_clicked(move |button| {
            close_dialog(button);
            App::get().start_call(first.id.clone());
        });
    }
    let header = adw::HeaderBar::new();
    header.pack_end(&actions);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .child(&content)
        .build();
    view.set_content(Some(&scroller));
    let dialog = adw::Dialog::builder()
        .title("Call details")
        .content_width(520)
        .content_height(680)
        .child(&view)
        .build();
    let p = player.clone();
    dialog.connect_closed(move |_| p.stop());
    dialog.present(Some(&app.window().window));

    let client = app.client();
    let ringid = call.ringid.clone();
    let over = call.state == CallState::Ended;
    glib::spawn_future_local(async move {
        let mut entries: Vec<TranscriptEntry> = Vec::new();
        let mut after = 0;
        // The whole transcript, a page at a time.
        loop {
            let c = client.clone();
            let id = ringid.clone();
            match runtime::run(async move { c.transcript(&id, after, Some(200)).await }).await {
                Ok(page) => {
                    let done = page.items.is_empty() || page.next_after_seq <= after;
                    let seen = after;
                    after = page.next_after_seq;
                    entries.extend(page.items.into_iter().filter(|e| e.seq > seen));
                    if done || entries.len() >= 5000 {
                        break;
                    }
                }
                Err(err) => {
                    transcript.append(&widgets::label(&widgets::error_text(&err), &["muted"]));
                    break;
                }
            }
        }
        loading.set_visible(false);
        let events: Vec<&TranscriptEntry> = entries
            .iter()
            .filter(|e| e.kind != EntryKind::Speech && !e.kind.is_private())
            .collect();
        for (index, entry) in events.iter().enumerate() {
            if let Some((_, text)) = describe_entry(entry, &me) {
                let danger = matches!(
                    entry.kind,
                    EntryKind::Declined | EntryKind::Missed | EntryKind::Busy
                );
                timeline.append(&timeline_row(
                    &text,
                    &offset_text(entry),
                    danger,
                    index + 1 == events.len(),
                ));
            }
        }
        timeline_heading.set_visible(!events.is_empty());
        if !over {
            transcript.append(&widgets::label(
                "What was said is here once the call is over.",
                &["muted"],
            ));
            return;
        }
        let mut spoken = 0;
        for entry in entries.iter().filter(|e| e.kind == EntryKind::Speech) {
            if let Some((speaker, text)) = describe_entry(entry, &me) {
                transcript.append(&entry_widget(speaker.as_deref(), &text));
                spoken += 1;
            }
        }
        if spoken == 0 {
            transcript.append(&widgets::label(
                "Nothing was said on this call.",
                &["muted"],
            ));
        }
    });
}
