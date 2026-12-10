//! "Start a session?" window (GTK 4), shown when the tablet app is opened
//! while the host is idle. GTK runs on one thread of its own for the life of
//! the process (it may only be used from the thread that initialised it).

use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

type Request = (String, Duration, mpsc::Sender<bool>);

fn requests() -> &'static Mutex<mpsc::Sender<Request>> {
    static TX: OnceLock<Mutex<mpsc::Sender<Request>>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Request>();
        std::thread::Builder::new()
            .name("inkwire-gtk".into())
            .spawn(move || run(rx))
            .expect("spawning the GTK thread");
        Mutex::new(tx)
    })
}

/// Ask whether to start a session with `tablet`. Blocks until answered;
/// closing the window, `timeout` or no display counts as no.
pub fn ask_connect(tablet: &str, timeout: Duration) -> bool {
    let (tx, rx) = mpsc::channel();
    if requests()
        .lock()
        .unwrap()
        .send((tablet.to_string(), timeout, tx))
        .is_err()
    {
        return false;
    }
    rx.recv().unwrap_or(false)
}

fn run(rx: mpsc::Receiver<Request>) {
    let ok = match gtk::init() {
        Ok(()) => true,
        Err(e) => {
            log::warn!("no connect prompt (GTK unavailable: {e})");
            false
        }
    };
    for (tablet, timeout, reply) in rx {
        let _ = reply.send(ok && show(&tablet, timeout));
    }
}

fn show(tablet: &str, timeout: Duration) -> bool {
    let answer = Rc::new(Cell::new(None::<bool>));
    // Fixed size (not resizable): tiling compositors such as Hyprland float it.
    let win = gtk::Window::builder()
        .title("Inkwire")
        .resizable(false)
        .build();
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 18);
    for m in [
        gtk::Box::set_margin_top,
        gtk::Box::set_margin_bottom,
        gtk::Box::set_margin_start,
        gtk::Box::set_margin_end,
    ] {
        m(&vbox, 24);
    }
    let label = gtk::Label::new(Some(&format!(
        "Inkwire was opened on {tablet}.\nStart a session?"
    )));
    label.set_justify(gtk::Justification::Center);
    vbox.append(&label);
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    buttons.set_halign(gtk::Align::Center);
    let no = gtk::Button::with_label("Not now");
    let yes = gtk::Button::with_label("Connect");
    yes.add_css_class("suggested-action");
    buttons.append(&no);
    buttons.append(&yes);
    vbox.append(&buttons);
    win.set_child(Some(&vbox));
    win.set_default_widget(Some(&yes));
    for (button, value) in [(&yes, true), (&no, false)] {
        let (a, w) = (answer.clone(), win.clone());
        button.connect_clicked(move |_| {
            a.set(Some(value));
            w.close();
        });
    }
    let keys = gtk::EventControllerKey::new();
    {
        let (a, w) = (answer.clone(), win.clone());
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape {
                a.set(Some(false));
                w.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }
    win.add_controller(keys);
    {
        let a = answer.clone();
        win.connect_close_request(move |_| {
            if a.get().is_none() {
                a.set(Some(false));
            }
            glib::Propagation::Proceed
        });
    }
    {
        // Harmless if it fires after an answer.
        let (a, w) = (answer.clone(), win.clone());
        glib::timeout_add_local_once(timeout, move || {
            if a.get().is_none() {
                a.set(Some(false));
                w.close();
            }
        });
    }
    win.present();
    yes.grab_focus();
    let ctx = glib::MainContext::default();
    while answer.get().is_none() {
        ctx.iteration(true);
    }
    win.destroy();
    while ctx.pending() {
        ctx.iteration(false);
    }
    answer.get().unwrap_or(false)
}
