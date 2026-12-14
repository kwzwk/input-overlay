mod catalog;
mod hid;
mod royuan;
mod royuan_boards;
mod soup;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;

use crate::input_event::InputEvent;
use crate::services::consts::{hid_to_vk, now_ms};
use royuan::{Board, Found};
use soup::Keyboard;

pub use catalog::{analog_choices, AnalogChoice, ANALOG_FIRMWARE_URL};

const MAX_KEYS: usize = 128;

//depth, timestamp
type Pressed = HashMap<u16, (f32, u64)>;

struct Shared {
    pressed: Mutex<Pressed>,
    stop: AtomicBool,

    //vid, pid
    connected: Mutex<HashSet<(u16, u16)>>,
    open: Mutex<Vec<Arc<Keyboard>>>,
    handles: Mutex<Vec<thread::JoinHandle<()>>>,
}

impl Shared {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn sleep(&self, total: Duration) {
        let deadline = Instant::now() + total;

        while !self.stopped() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(200).min(deadline - Instant::now()));
        }
    }

    fn spawn(self: &Arc<Self>, name: &str, work: impl FnOnce(&Arc<Shared>) + Send + 'static) -> bool {
        let shared = Arc::clone(self);

        match thread::Builder::new().name(name.into()).spawn(move || work(&shared)) {
            Ok(handle) => {
                self.handles.lock().unwrap().push(handle);
                true
            }

            Err(e) => {
                tracing::error!("analog: failed to spawn {name}: {e}");
                false
            }
        }
    }
}

pub struct AnalogThread {
    shared: Arc<Shared>,
}

impl AnalogThread {
    //vid or pid
    pub fn start(tx: UnboundedSender<InputEvent>, filter: &str, flush_hz: u32) -> Self {
        let shared = Arc::new(Shared {
            pressed: Mutex::new(HashMap::new()),
            stop: AtomicBool::new(false),
            connected: Mutex::new(HashSet::new()),
            open: Mutex::new(Vec::new()),
            handles: Mutex::new(Vec::new()),
        });

        let interval = Duration::from_micros(1_000_000 / flush_hz.max(1) as u64);
        let filter = filter.to_string();

        shared.spawn("AnalogFlush", move |shared| flush(shared, &tx, interval));
        shared.spawn("AnalogDiscovery", move |shared| discover(shared, &filter, interval));

        AnalogThread { shared }
    }
}

impl Drop for AnalogThread {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);

        //discovery cat still add a thread while this runs
        loop {
            let handles = std::mem::take(&mut *self.shared.handles.lock().unwrap());

            if handles.is_empty() {
                break;
            }

            for handle in handles {
                while !handle.is_finished() {
                    for keyboard in self.shared.open.lock().unwrap().iter() {
                        keyboard.cancel();
                    }

                    thread::sleep(Duration::from_millis(50));
                }

                let _ = handle.join();
            }
        }
    }
}

fn flush(shared: &Arc<Shared>, tx: &UnboundedSender<InputEvent>, interval: Duration) {
    let mut sent: HashMap<u16, f32> = HashMap::new();

    while !shared.stopped() {
        thread::sleep(interval);

        let pressed = shared.pressed.lock().unwrap().clone();

        for (&rawcode, &(depth, timestamp)) in &pressed {
            if sent.insert(rawcode, depth) != Some(depth) {
                let _ = tx.send(InputEvent::AnalogDepth { rawcode, depth, timestamp });
            }
        }

        let timestamp = now_ms();

        sent.retain(|&rawcode, _| {
            let held = pressed.contains_key(&rawcode);

            if !held {
                let _ = tx.send(InputEvent::AnalogDepth { rawcode, depth: 0.0, timestamp });
            }

            held
        });
    }
}

//rescans new keyboard
fn discover(shared: &Arc<Shared>, filter: &str, interval: Duration) {
    let mut permission_warned = HashSet::new();

    while !shared.stopped() {
        let soup = if filter == catalog::ROYUAN_ID {
            discover_royuan(shared, &mut permission_warned);
            Vec::new()
        } else {
            Keyboard::all()
        };

        for keyboard in soup {
            let (vid, pid) = keyboard.ids;

            if !catalog::wanted(filter, vid, pid) || shared.connected.lock().unwrap().contains(&keyboard.ids) {
                continue;
            }

            if !keyboard.have_permission {
                if permission_warned.insert(keyboard.ids) {
                    tracing::warn!("analog: no permission to open {} vid=0x{vid:04X} pid=0x{pid:04X}", keyboard.name);
                }

                continue;
            }

            tracing::info!("analog: found {} vid=0x{vid:04X} pid=0x{pid:04X}", keyboard.name);
            shared.connected.lock().unwrap().insert(keyboard.ids);

            if !shared.spawn("AnalogHID", move |shared| read(shared, keyboard, interval)) {
                shared.connected.lock().unwrap().remove(&(vid, pid));
            }
        }

        let idle = shared.connected.lock().unwrap().is_empty();

        shared.sleep(Duration::from_secs(if idle { 3 } else { 15 }));
    }
}

fn discover_royuan(shared: &Arc<Shared>, permission_warned: &mut HashSet<(u16, u16)>) {
    let connected = shared.connected.lock().unwrap().clone();

    for found in Board::find(|vid, pid| connected.contains(&(vid, pid))) {
        let board = match found {
            Found::Board(board) => *board,

            Found::NoPermission(vid, pid) => {
                if permission_warned.insert((vid, pid)) {
                    tracing::warn!("analog: no permission to open royuan board vid=0x{vid:04X} pid=0x{pid:04X}, needs a udev rule");
                }

                continue;
            }
        };

        let (vid, pid) = board.ids;

        if !shared.connected.lock().unwrap().insert(board.ids) {
            continue;
        }

        tracing::info!("analog: found {} vid=0x{vid:04X} pid=0x{pid:04X}", board.name);

        if !shared.spawn("AnalogHID", move |shared| read_royuan(shared, board)) {
            shared.connected.lock().unwrap().remove(&(vid, pid));
        }
    }
}

//the board pushes reports on its own, one listener per vendor node
fn read_royuan(shared: &Arc<Shared>, board: Board) {
    const KEEP_ALIVE: Duration = Duration::from_secs(5);

    let board = Arc::new(board);

    if !board.start() {
        tracing::warn!("analog: {} did not take the travel stream request", board.name);
        shared.connected.lock().unwrap().remove(&board.ids);

        return;
    }

    tracing::info!("analog: device connected");

    let listeners: Vec<_> = board
        .inputs()
        .iter()
        .copied()
        .filter_map(|node| {
            let (board, shared) = (Arc::clone(&board), Arc::clone(shared));

            thread::Builder::new()
                .name("AnalogHIDNode".into())
                .spawn(move || {
                    board.listen(node, |keys| {
                        let pressed: Pressed = keys
                            .iter()
                            .filter_map(|&(usage, depth, timestamp)| Some((hid_to_vk(usage as u16)?, (depth, timestamp))))
                            .collect();

                        *shared.pressed.lock().unwrap() = pressed;
                    })
                })
                .ok()
        })
        .collect();

    let mut alive = Instant::now();

    while !shared.stopped() && !board.disconnected() {
        thread::sleep(Duration::from_millis(200));

        if alive.elapsed() >= KEEP_ALIVE {
            board.keep_alive();
            alive = Instant::now();
        }
    }

    board.stop();

    for listener in listeners {
        while !listener.is_finished() {
            board.cancel();
            thread::sleep(Duration::from_millis(50));
        }

        let _ = listener.join();
    }

    shared.pressed.lock().unwrap().clear();
    shared.connected.lock().unwrap().remove(&board.ids);

    let reason = if shared.stopped() { "stopped" } else { "disconnected" };

    tracing::info!("analog: {} {reason}", board.name);
}

fn read(shared: &Arc<Shared>, keyboard: Keyboard, interval: Duration) {
    let keyboard = Arc::new(keyboard);
    let mut scancodes = [0u8; MAX_KEYS];
    let mut depths = [0f32; MAX_KEYS];

    shared.open.lock().unwrap().push(Arc::clone(&keyboard));
    tracing::info!("analog: device connected");

    while !shared.stopped() && !keyboard.disconnected() {
        let started = Instant::now();
        let count = keyboard.read(&mut scancodes, &mut depths);
        let timestamp = now_ms();

        let pressed: Pressed = scancodes[..count]
            .iter()
            .zip(&depths[..count])
            .filter_map(|(&scancode, &depth)| Some((hid_to_vk(scancode as u16)?, (depth, timestamp))))
            .collect();

        *shared.pressed.lock().unwrap() = pressed;

        if keyboard.is_poll {
            thread::sleep(interval.saturating_sub(started.elapsed()));
        }
    }

    shared.pressed.lock().unwrap().clear();
    shared.open.lock().unwrap().retain(|open| !Arc::ptr_eq(open, &keyboard));
    shared.connected.lock().unwrap().remove(&keyboard.ids);

    let reason = if shared.stopped() { "stopped" } else { "disconnected" };

    tracing::info!("analog: device {reason}");
}
