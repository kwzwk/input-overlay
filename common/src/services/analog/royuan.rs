//royuan gen2 magnetic boards: monsgeek, akko, epomaker, womier... the tmr/he ones
//soup doesnt know them, so this speaks their vendor protocol over raw hid
//protocol from sharkfin docs/PROTOCOL.md https://github.com/dniminenn/sharkfin
//
//settings: 64 byte feature reports, report id 0, on the 0xFFFF:1/2 collection
//live travel: 0x1B 01 makes the board stream [5, 0x1B, lo, hi, slot] input reports
//on its 0xFFFF collections for every key past ~15 counts, and once more with 0 on release.
//a key held still sends nothing. the flag lives in ram, cable only

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use super::hid::{Hid, HidList};
use super::royuan_boards::BOARDS;
use crate::services::consts::now_ms;

const REPORT_LEN: usize = 64;
const USAGE_PAGE: u16 = 0xFFFF;

//settings collection, almost every board says 2.. some 1
const SETTINGS_USAGES: [u16; 2] = [0x0001, 0x0002];

const IDENTIFY: u8 = 0x8F;
const GET_PROFILE: u8 = 0x84;
const GET_KEYMATRIX: u8 = 0x8A;
const TRAVEL_STREAM: u8 = 0x1B;
const TRAVEL_REPORT_ID: u8 = 5;

pub const SLOTS: usize = 128;
const KEYMAP_PAGES: u8 = 8;

//firmware stalls its control endpoint on faster writes
const WRITE_GAP: Duration = Duration::from_millis(12);
const SETTLE: Duration = Duration::from_millis(10);
const REPLY_TRIES: u32 = 5;

//what a fully pressed key reads at least.. grows to the deepest press seen.
//tk75he v2 bottoms out at 4.05mm
const MIN_FULL_TRAVEL_MM: f64 = 3.5;

//byte 7 = 0xFF - sum(0..=6)
pub fn packet(opcode: u8, payload: &[u8]) -> [u8; REPORT_LEN] {
    let mut buf = [0u8; REPORT_LEN];

    buf[0] = opcode;
    buf[1..1 + payload.len()].copy_from_slice(payload);

    let sum: u32 = buf[..7].iter().map(|&b| b as u32).sum();
    buf[7] = 0xFF - (sum & 0xFF) as u8;

    buf
}

//[id, 0x1B, lo, hi, slot] -> slot, counts
pub fn parse_travel(report: &[u8]) -> Option<(u8, u16)> {
    match report {
        [TRAVEL_REPORT_ID, TRAVEL_STREAM, lo, hi, slot, ..] => Some((*slot, u16::from_le_bytes([*lo, *hi]))),
        _ => None,
    }
}

//[0x8F, id u32 le, .., .., rev lo, rev hi] -> device id, firmware revision
pub fn parse_identify(reply: &[u8; REPORT_LEN]) -> Option<(u32, Option<u16>)> {
    //some boards echo the request with byte 3 = FF for everything
    let mut refused = packet(IDENTIFY, &[]);
    refused[3] = 0xFF;

    if reply[0] != IDENTIFY || *reply == refused {
        return None;
    }

    let id = u32::from_le_bytes([reply[1], reply[2], reply[3], reply[4]]);
    let revision = u16::from_le_bytes([reply[7], reply[8]]);

    Some((id, (revision != 0).then_some(revision)))
}

//one travel count in mm, by firmware: tenths below 3.00, hundredths from 3.00, half from 5.00
pub fn unit_mm(revision: Option<u16>) -> f64 {
    match revision {
        Some(r) if r >= 0x0500 => 0.005,
        Some(r) if r < 0x0300 => 0.1,
        _ => 0.01,
    }
}

//keymap slot -> hid usage. [0, 0, usage, 0] is a plain key, everything else (fn, macros, media, combos) isnt one
pub fn slot_usage(entry: [u8; 4]) -> Option<u8> {
    match entry {
        [0, 0, usage, 0] if (0x04..=0xE7).contains(&usage) => Some(usage),
        _ => None,
    }
}

pub fn keymap_from_pages(pages: &[u8]) -> [Option<u8>; SLOTS] {
    let mut keymap = [None; SLOTS];

    for (slot, entry) in pages.chunks_exact(4).take(SLOTS).enumerate() {
        keymap[slot] = slot_usage([entry[0], entry[1], entry[2], entry[3]]);
    }

    keymap
}

pub fn is_known_product(vid: u16, pid: u16) -> bool {
    BOARDS.iter().any(|&(_, v, p, _)| v == vid && p == pid)
}

pub fn board_name(id: u32) -> Option<&'static str> {
    BOARDS.iter().find(|&&(board, ..)| board == id).map(|&(.., name)| name)
}

struct Travel {
    counts: [u16; SLOTS],
    stamps: [u64; SLOTS],
    full: u16,
}

pub struct Board {
    pub name: String,
    pub ids: (u16, u16),
    settings: usize,
    nodes: Vec<Hid>,

    //nodes with input reports.. on windows the settings collection has none
    inputs: Vec<usize>,
    listening: AtomicUsize,

    unit_mm: f64,
    keymap: Mutex<[Option<u8>; SLOTS]>,
    profile: Mutex<Option<u8>>,
    travel: Mutex<Travel>,

    last_write: Mutex<Instant>,
    done: AtomicBool,
    gone: AtomicBool,
}

pub enum Found {
    Board(Box<Board>),

    //linux without udev rules
    NoPermission(u16, u16),
}

impl Board {
    //every royuan magnetic board on a cable that identifies as one we know
    pub fn find(skip: impl Fn(u16, u16) -> bool) -> Vec<Found> {
        let Some(mut list) = HidList::all() else {
            return Vec::new();
        };

        let candidates: Vec<usize> = (0..list.len())
            .filter(|&i| {
                let info = list.info(i);

                info.usage_page == USAGE_PAGE
                    && is_known_product(info.vendor_id, info.product_id)
                    && !skip(info.vendor_id, info.product_id)
            })
            .collect();

        let mut used = vec![false; list.len()];
        let mut found = Vec::new();

        for &settings in &candidates {
            let info = list.info(settings);

            if used[settings] || !SETTINGS_USAGES.contains(&info.usage) || info.feature_len < REPORT_LEN as u16 {
                continue;
            }

            if !info.have_permission() {
                found.push(Found::NoPermission(info.vendor_id, info.product_id));
                continue;
            }

            let same_ids = |i: usize| {
                let o = list.info(i);
                (o.vendor_id, o.product_id) == (info.vendor_id, info.product_id)
            };

            //serials can be missing, then one board of these ids owns all its nodes
            let alone = candidates
                .iter()
                .filter(|&&i| same_ids(i) && SETTINGS_USAGES.contains(&list.info(i).usage) && list.info(i).feature_len >= REPORT_LEN as u16)
                .count()
                == 1;

            //the settings node first, then every other 0xFFFF node of the same board that has input reports
            let mut picked = vec![settings];

            picked.extend(candidates.iter().copied().filter(|&other| {
                let o = list.info(other);

                other != settings
                    && !used[other]
                    && same_ids(other)
                    && o.input_len > 1
                    && o.have_permission()
                    && (alone || list.same_device(settings, other))
            }));

            let inputs: Vec<usize> = (0..picked.len()).filter(|&n| list.info(picked[n]).input_len > 1).collect();

            for (n, &i) in picked.iter().enumerate() {
                let o = list.info(i);
                tracing::info!(
                    "analog: royuan node {n}: usage 0x{:04X}:0x{:04X} input {} feature {}",
                    o.usage_page,
                    o.usage,
                    o.input_len,
                    o.feature_len
                );
            }

            for &i in &picked {
                used[i] = true;
            }

            let nodes: Vec<Hid> = picked.iter().filter_map(|&i| list.take(i)).collect();

            if nodes.len() != picked.len() {
                continue;
            }

            if inputs.is_empty() {
                tracing::warn!("analog: royuan board vid=0x{:04X} pid=0x{:04X} has no vendor input collection to read travel from", info.vendor_id, info.product_id);
                continue;
            }

            if let Some(board) = Board::open(nodes, inputs, (info.vendor_id, info.product_id)) {
                found.push(Found::Board(Box::new(board)));
            }
        }

        found
    }

    fn open(nodes: Vec<Hid>, inputs: Vec<usize>, ids: (u16, u16)) -> Option<Board> {
        let mut board = Board {
            name: String::new(),
            ids,
            settings: 0,
            nodes,
            listening: AtomicUsize::new(inputs.len()),
            inputs,
            unit_mm: unit_mm(None),
            keymap: Mutex::new([None; SLOTS]),
            profile: Mutex::new(None),
            travel: Mutex::new(Travel {
                counts: [0; SLOTS],
                stamps: [0; SLOTS],
                full: 0,
            }),
            last_write: Mutex::new(Instant::now() - WRITE_GAP),
            done: AtomicBool::new(false),
            gone: AtomicBool::new(false),
        };

        //identify is read only and the same on every family.. nothing gets written before this answers
        let (id, revision) = (0..3).find_map(|_| parse_identify(&board.roundtrip(IDENTIFY, &[])?))?;

        let Some(name) = board_name(id) else {
            tracing::info!("analog: royuan board id {id} is not a known magnetic gen2 board, skipping");
            return None;
        };

        board.name = name.to_string();
        board.unit_mm = unit_mm(revision);

        Some(board)
    }

    pub fn inputs(&self) -> &[usize] {
        &self.inputs
    }

    pub fn disconnected(&self) -> bool {
        self.gone.load(Ordering::Relaxed)
    }

    fn send(&self, pkt: &[u8; REPORT_LEN]) -> bool {
        let mut last = self.last_write.lock().unwrap();
        let wait = WRITE_GAP.saturating_sub(last.elapsed());

        if !wait.is_zero() {
            thread::sleep(wait);
        }

        let mut wire = [0u8; REPORT_LEN + 1];
        wire[1..].copy_from_slice(pkt);

        let ok = self.nodes[self.settings].send_feature(&wire);
        *last = Instant::now();

        ok
    }

    fn read(&self) -> Option<[u8; REPORT_LEN]> {
        let mut wire = [0u8; REPORT_LEN + 1];
        let n = self.nodes[self.settings].get_feature(&mut wire);

        if n < 8 {
            return None;
        }

        //some platforms keep the report id byte
        let mut out = [0u8; REPORT_LEN];

        if wire[0] == 0 && n == REPORT_LEN + 1 {
            out.copy_from_slice(&wire[1..]);
        } else {
            let len = n.min(REPORT_LEN);
            out[..len].copy_from_slice(&wire[..len]);
        }

        Some(out)
    }

    fn roundtrip(&self, opcode: u8, payload: &[u8]) -> Option<[u8; REPORT_LEN]> {
        if !self.send(&packet(opcode, payload)) {
            return None;
        }

        for attempt in 0..REPLY_TRIES {
            thread::sleep(SETTLE * (attempt + 1));

            if let Some(reply) = self.read().filter(|reply| reply[0] == opcode) {
                return Some(reply);
            }
        }

        None
    }

    fn read_profile(&self) -> Option<u8> {
        self.roundtrip(GET_PROFILE, &[]).map(|reply| reply[1]).filter(|&profile| profile < 8)
    }

    //base layer, windows host layer. pages come back raw without an opcode echo
    fn read_keymap(&self, profile: u8) -> Option<[Option<u8>; SLOTS]> {
        let mut pages = Vec::with_capacity(KEYMAP_PAGES as usize * REPORT_LEN);

        for page in 0..KEYMAP_PAGES {
            if !self.send(&packet(GET_KEYMATRIX, &[profile, 0xFF, page, 0])) {
                return None;
            }

            thread::sleep(SETTLE);
            pages.extend_from_slice(&self.read()?);
        }

        Some(keymap_from_pages(&pages))
    }

    //rereads the keymap when the profile changed
    fn sync_keymap(&self) {
        let Some(profile) = self.read_profile() else {
            return;
        };

        if *self.profile.lock().unwrap() == Some(profile) {
            return;
        }

        match self.read_keymap(profile) {
            Some(keymap) => {
                let keys = keymap.iter().flatten().count();
                tracing::info!("analog: {} profile {profile}, {keys} keys mapped", self.name);

                *self.keymap.lock().unwrap() = keymap;
                *self.profile.lock().unwrap() = Some(profile);
            }

            None => tracing::warn!("analog: {} keymap read failed", self.name),
        }
    }

    pub fn start(&self) -> bool {
        self.sync_keymap();

        self.send(&packet(TRAVEL_STREAM, &[1]))
    }

    //something else (sharkfin) may have switched the stream off, any nonzero flag starts it again
    pub fn keep_alive(&self) {
        if !self.send(&packet(TRAVEL_STREAM, &[1])) {
            self.gone.store(true, Ordering::Relaxed);
            return;
        }

        self.sync_keymap();
    }

    //stream off, then wakes up the listeners
    pub fn stop(&self) {
        self.done.store(true, Ordering::Relaxed);

        if !self.disconnected() {
            self.send(&packet(TRAVEL_STREAM, &[0]));
        }
    }

    pub fn cancel(&self) {
        for node in &self.nodes {
            node.cancel();
        }
    }

    //reads one node until stop or unplug. publish gets hid usage, depth 0to1, timestamp of every pressed key
    pub fn listen(&self, node: usize, publish: impl Fn(&[(u8, f32, u64)])) {
        let mut buf = [0u8; REPORT_LEN + 1];
        let mut keys = Vec::with_capacity(SLOTS);

        while !self.done.load(Ordering::Relaxed) {
            let n = self.nodes[node].receive(&mut buf);

            //cancelled, unplugged, or a node that cant be read.. the board is gone once no node is left
            if n == 0 {
                if !self.done.load(Ordering::Relaxed) {
                    tracing::warn!("analog: {} stopped reading node {node}", self.name);

                    if self.listening.fetch_sub(1, Ordering::Relaxed) == 1 {
                        self.gone.store(true, Ordering::Relaxed);
                    }
                }

                break;
            }

            let Some((slot, counts)) = parse_travel(&buf[..n]) else {
                continue;
            };

            let mut travel = self.travel.lock().unwrap();
            let slot = slot as usize;

            if slot >= SLOTS {
                continue;
            }

            travel.counts[slot] = counts;
            travel.stamps[slot] = now_ms();
            travel.full = travel.full.max(counts);

            let full = (travel.full as f64 * self.unit_mm).max(MIN_FULL_TRAVEL_MM);
            let keymap = self.keymap.lock().unwrap();

            keys.clear();
            keys.extend((0..SLOTS).filter(|&s| travel.counts[s] > 0).filter_map(|s| {
                let depth = (travel.counts[s] as f64 * self.unit_mm / full).min(1.0) as f32;

                Some((keymap[s]?, depth, travel.stamps[s]))
            }));

            publish(&keys);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_carry_the_bit7_checksum() {
        let on = packet(TRAVEL_STREAM, &[1]);
        assert_eq!(&on[..8], &[0x1B, 1, 0, 0, 0, 0, 0, 0xFF - 0x1C]);

        let identify = packet(IDENTIFY, &[]);
        assert_eq!(identify[7], 0xFF - 0x8F);
    }

    #[test]
    fn travel_reports_are_id_5_opcode_1b() {
        assert_eq!(parse_travel(&[5, 0x1B, 0x2A, 0x03, 7]), Some((7, 0x032A)));
        assert_eq!(parse_travel(&[5, 0x1B, 0, 0, 7, 0, 0]), Some((7, 0)));
        assert_eq!(parse_travel(&[5, 0x0F, 1, 0, 7]), None);
        assert_eq!(parse_travel(&[6, 0x1B, 0x2A, 0x03, 7]), None);
        assert_eq!(parse_travel(&[5, 0x1B, 0x2A]), None);
    }

    #[test]
    fn identify_gives_id_and_revision() {
        let mut reply = [0u8; REPORT_LEN];
        reply[0] = IDENTIFY;
        reply[1..5].copy_from_slice(&2949u32.to_le_bytes());
        reply[7] = 0x07;
        reply[8] = 0x05;

        assert_eq!(parse_identify(&reply), Some((2949, Some(0x0507))));

        let mut refused = packet(IDENTIFY, &[]);
        refused[3] = 0xFF;
        assert_eq!(parse_identify(&refused), None);

        reply[0] = 0;
        assert_eq!(parse_identify(&reply), None);
    }

    #[test]
    fn unit_follows_firmware() {
        assert_eq!(unit_mm(Some(0x0507)), 0.005);
        assert_eq!(unit_mm(Some(0x0309)), 0.01);
        assert_eq!(unit_mm(Some(0x0214)), 0.1);
        assert_eq!(unit_mm(None), 0.01);
    }

    #[test]
    fn only_plain_keys_map() {
        assert_eq!(slot_usage([0, 0, 0x04, 0]), Some(0x04));
        assert_eq!(slot_usage([0, 0, 0xE0, 0]), Some(0xE0));
        assert_eq!(slot_usage([0x0A, 1, 0, 0]), None);
        assert_eq!(slot_usage([3, 0, 0xE9, 0]), None);
        assert_eq!(slot_usage([0, 0x02, 0x04, 0]), None);
        assert_eq!(slot_usage([0, 0, 0, 0]), None);

        let mut pages = vec![0u8; 512];
        pages[4..8].copy_from_slice(&[0, 0, 0x29, 0]);
        let keymap = keymap_from_pages(&pages);
        assert_eq!(keymap[0], None);
        assert_eq!(keymap[1], Some(0x29));
    }

    #[test]
    fn monsgeek_tmr_boards_are_listed() {
        assert!(is_known_product(0x3151, 0x5030));
        assert_eq!(board_name(2949), Some("MonsGeek M1 V5 TMR"));
        assert_eq!(board_name(69), None);
    }
}
