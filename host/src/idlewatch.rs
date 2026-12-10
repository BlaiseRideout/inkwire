//! While the host is idle (the session was ended on purpose), keep the
//! tablet's USB accessory open and listen. The app sends `HELLO_DEVICE` each
//! time it opens the accessory; when that says the user just opened the app
//! (`HELLO_USER_OPENED`, PROTOCOL.md §4) the host asks "Start a session?" and
//! starts one on this stream if the answer is yes. Other `HELLO_DEVICE`s are
//! kept for "Start session" in the tray, since the tablet won't repeat them.

use crate::proto::{self, HelloDevice, msg};
use crate::transport::Link;
use log::{debug, info};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// How long the prompt stays up before it counts as "not now".
const PROMPT_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Default)]
struct State {
    /// The latest `HELLO_DEVICE` on the open accessory, as raw message bytes.
    hello: Option<Vec<u8>>,
    /// The stream to start a session on (the user said yes).
    accepted: Option<Link>,
    /// Ends a blocked read on the open accessory.
    shutdown: Option<Arc<dyn Fn() + Send + Sync>>,
}

pub struct IdleWatch {
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<State>>,
    thread: Option<JoinHandle<()>>,
}

impl IdleWatch {
    pub fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(State::default()));
        let (s, st) = (stop.clone(), state.clone());
        let thread = std::thread::Builder::new()
            .name("inkwire-idle-usb".into())
            .spawn(move || run(&s, &st))
            .ok();
        IdleWatch {
            stop,
            state,
            thread,
        }
    }

    /// The stream to start a session on, once the user accepted the prompt.
    /// Its reader replays the `HELLO_DEVICE` first.
    pub fn accepted(&self) -> Option<Link> {
        self.state.lock().unwrap().accepted.take()
    }

    /// Stop watching (closing the accessory). Returns the `HELLO_DEVICE`
    /// the tablet already sent, if any, to replay on the next accessory link.
    pub fn stop(mut self) -> Option<Vec<u8>> {
        self.stop.store(true, Ordering::SeqCst);
        let shutdown = self.state.lock().unwrap().shutdown.clone();
        if let Some(f) = shutdown {
            f();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let mut st = self.state.lock().unwrap();
        st.accepted = None;
        st.hello.take()
    }
}

/// A link whose reader first yields `raw` (an already-read message).
pub fn replay(link: Link, raw: Vec<u8>) -> Link {
    Link {
        reader: Box::new(std::io::Cursor::new(raw).chain(link.reader)),
        ..link
    }
}

fn run(stop: &AtomicBool, state: &Mutex<State>) {
    while !stop.load(Ordering::SeqCst) {
        let link = match crate::aoa::open_existing() {
            Some(Ok(l)) => l,
            Some(Err(e)) => {
                debug!("idle: can't open the USB accessory: {e:#}");
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            None => {
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        let Link {
            mut reader,
            writer,
            kind,
            shutdown,
        } = link;
        let shutdown: Arc<dyn Fn() + Send + Sync> = Arc::from(shutdown);
        state.lock().unwrap().shutdown = Some(shutdown.clone());
        if stop.load(Ordering::SeqCst) {
            shutdown();
        }
        loop {
            let m = match proto::read_msg(&mut reader) {
                Ok(m) => m,
                Err(e) => {
                    debug!("idle: accessory closed: {e:#}");
                    break;
                }
            };
            if m.ty != msg::HELLO_DEVICE {
                continue; // nothing else comes before HELLO_HOST
            }
            let mut raw = Vec::with_capacity(m.payload.len() + proto::HEADER_LEN);
            let _ = proto::write_msg(&mut raw, m.ty, m.flags, &m.payload);
            state.lock().unwrap().hello = Some(raw.clone());
            if m.flags & proto::HELLO_USER_OPENED == 0 || stop.load(Ordering::SeqCst) {
                continue;
            }
            let name = HelloDevice::decode(&m.payload)
                .map(|d| d.name)
                .unwrap_or_else(|_| "the tablet".into());
            info!("Inkwire was opened on {name}; asking whether to start a session");
            if crate::prompt::ask_connect(&name, PROMPT_TIMEOUT) && !stop.load(Ordering::SeqCst) {
                let sd = shutdown.clone();
                let link = Link {
                    reader,
                    writer,
                    kind,
                    shutdown: Box::new(move || sd()),
                };
                let mut st = state.lock().unwrap();
                st.shutdown = None;
                st.hello = None;
                st.accepted = Some(replay(link, raw));
                return;
            }
        }
        let mut st = state.lock().unwrap();
        st.shutdown = None;
        if stop.load(Ordering::SeqCst) {
            return; // keep `hello` for the caller
        }
        st.hello = None; // unplugged
        drop(st);
        std::thread::sleep(Duration::from_secs(1));
    }
}
