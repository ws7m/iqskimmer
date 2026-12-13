//! Party Hams Logger connection: ask the logger whether each decoded callsign has already been
//! worked on this band and mode, so new stations can be shown in green.
//!
//! The logger serves a line-oriented TCP API (Logs → Skimmer API… in Party Hams Logger):
//!
//! ```text
//! CHECK <call> <freq Hz> CW  ->  NEW <call> <band> CW | WORKED <call> <band> CW | ERR <reason>
//! REV                        ->  REV <token>            (changes whenever the log changes)
//! HELLO                      ->  PARTYHAMS 1 <contest> <station call>
//! ```
//!
//! Lookups never block the GUI: [`PartyHams::is_new`] answers from a cache and queues unknown
//! calls for a background thread, which keeps one connection open, reconnects if it drops,
//! and empties the cache whenever the log's revision token moves (a QSO was logged).

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 52001;
/// Mode sent with every lookup: IQ Skimmer only decodes CW.
const MODE: &str = "CW";
/// How often to ask whether the log changed.
const REV_INTERVAL: Duration = Duration::from_secs(1);
/// Wait between connection attempts while the logger isn't reachable.
const RETRY: Duration = Duration::from_secs(3);
const IO_TIMEOUT: Duration = Duration::from_secs(3);
/// Decoding noise produces many call-like words; forget them all past this many.
const MAX_CACHE: usize = 20_000;

/// Amateur bands, matching Party Hams Logger's band plan.
const BANDS: &[(&str, f64, f64)] = &[
    ("160m", 1.8e6, 2.0e6),
    ("80m", 3.5e6, 4.0e6),
    ("60m", 5.33e6, 5.405e6),
    ("40m", 7.0e6, 7.3e6),
    ("30m", 10.1e6, 10.15e6),
    ("20m", 14.0e6, 14.35e6),
    ("17m", 18.068e6, 18.168e6),
    ("15m", 21.0e6, 21.45e6),
    ("12m", 24.89e6, 24.99e6),
    ("10m", 28.0e6, 29.7e6),
    ("6m", 50.0e6, 54.0e6),
    ("2m", 144.0e6, 148.0e6),
];

/// The band containing `hz`, if any.
pub fn band_for(hz: f64) -> Option<&'static str> {
    BANDS.iter().find(|(_, lo, hi)| (*lo..=*hi).contains(&hz)).map(|(b, _, _)| *b)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Worked {
    /// Not in the log on this band and mode.
    New,
    /// Already in the log on this band and mode.
    Worked,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Link {
    Off,
    /// Trying to reach the logger; the last error, if any.
    Connecting(String),
    /// Connected; the logger's greeting (contest and station call).
    Connected(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry {
    Pending,
    Known(Worked),
}

struct Shared {
    cache: HashMap<(String, &'static str), Entry>,
    link: Link,
}

pub struct PartyHams {
    shared: Arc<Mutex<Shared>>,
    /// Calls to look up; dropping it stops the worker.
    tx: Option<Sender<(String, &'static str, f64)>>,
    config: (bool, String, u16),
}

impl Default for PartyHams {
    fn default() -> Self {
        Self {
            shared: Arc::new(Mutex::new(Shared { cache: HashMap::new(), link: Link::Off })),
            tx: None,
            config: (false, String::new(), 0),
        }
    }
}

impl PartyHams {
    /// Turn the connection on or off, or point it at another logger. A no-op if unchanged.
    pub fn configure(&mut self, enabled: bool, host: &str, port: u16) {
        let config = (enabled, host.trim().to_string(), port);
        if config == self.config {
            return;
        }
        self.config = config;
        self.tx = None; // the old worker exits once it notices
        let shared = Arc::new(Mutex::new(Shared { cache: HashMap::new(), link: Link::Off }));
        self.shared = shared.clone();
        if !enabled || self.config.1.is_empty() {
            return;
        }
        shared.lock().link = Link::Connecting(String::new());
        let (tx, rx) = unbounded();
        self.tx = Some(tx);
        let addr = format!("{}:{}", self.config.1, port);
        std::thread::Builder::new()
            .name("partyhams".into())
            .spawn(move || worker(addr, rx, shared))
            .expect("spawn Party Hams thread");
    }

    pub fn enabled(&self) -> bool {
        self.tx.is_some()
    }

    pub fn link(&self) -> Link {
        self.shared.lock().link.clone()
    }

    /// Whether `call`, heard at `hz` (absolute), is in the log on that band in CW. `None` while
    /// the answer isn't known yet (it is looked up in the background), when the connection is
    /// off, or when `hz` is outside the amateur bands.
    pub fn status(&self, call: &str, hz: f64) -> Option<Worked> {
        let tx = self.tx.as_ref()?;
        let band = band_for(hz)?;
        let mut s = self.shared.lock();
        if !matches!(s.link, Link::Connected(_)) {
            return None;
        }
        let key = (call.to_string(), band);
        match s.cache.get(&key) {
            Some(Entry::Known(w)) => Some(*w),
            Some(Entry::Pending) => None,
            None => {
                if s.cache.len() >= MAX_CACHE {
                    s.cache.clear();
                }
                s.cache.insert(key, Entry::Pending);
                let _ = tx.send((call.to_string(), band, hz));
                None
            }
        }
    }

    /// True if the logger says `call` hasn't been worked on this band in CW.
    pub fn is_new(&self, call: &str, hz: f64) -> bool {
        self.status(call, hz) == Some(Worked::New)
    }
}

/// One connection to the logger, with a reader for its replies.
struct Conn {
    stream: TcpStream,
    reader: BufReader<TcpStream>,
}

impl Conn {
    fn open(addr: &str) -> Result<Self, String> {
        let sock = addr
            .to_socket_addrs()
            .map_err(|e| format!("{addr}: {e}"))?
            .next()
            .ok_or_else(|| format!("{addr}: no address"))?;
        let stream = TcpStream::connect_timeout(&sock, IO_TIMEOUT).map_err(|e| format!("{addr}: {e}"))?;
        stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
        stream.set_write_timeout(Some(IO_TIMEOUT)).ok();
        stream.set_nodelay(true).ok();
        let reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
        Ok(Self { stream, reader })
    }

    /// Send one request line and read its one reply line.
    fn ask(&mut self, line: &str) -> Result<String, String> {
        self.stream.write_all(format!("{line}\n").as_bytes()).map_err(|e| e.to_string())?;
        let mut reply = String::new();
        match self.reader.read_line(&mut reply) {
            Ok(0) => Err("Party Hams Logger closed the connection".into()),
            Ok(_) => Ok(reply.trim().to_string()),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// `NEW W1AW 20m CW` → `Some(New)`, `WORKED …` → `Some(Worked)`; anything else is `None`.
pub fn parse_reply(reply: &str) -> Option<Worked> {
    match reply.split_whitespace().next()? {
        "NEW" => Some(Worked::New),
        "WORKED" => Some(Worked::Worked),
        _ => None,
    }
}

fn worker(addr: String, rx: Receiver<(String, &'static str, f64)>, shared: Arc<Mutex<Shared>>) {
    loop {
        let mut conn = match Conn::open(&addr).and_then(|mut c| c.ask("HELLO").map(|h| (c, h))) {
            Ok((c, hello)) if hello.starts_with("PARTYHAMS") => {
                // "PARTYHAMS 1 <contest> <call>" → "<contest> <call>"
                let who = hello.split_whitespace().skip(2).collect::<Vec<_>>().join(" ");
                shared.lock().link = Link::Connected(who);
                c
            }
            Ok((_, hello)) => {
                shared.lock().link = Link::Connecting(format!("{addr} isn't Party Hams Logger ({hello})"));
                if wait_or_quit(&rx, RETRY) {
                    return;
                }
                continue;
            }
            Err(e) => {
                shared.lock().link = Link::Connecting(e);
                if wait_or_quit(&rx, RETRY) {
                    return;
                }
                continue;
            }
        };
        let err = serve(&mut conn, &rx, &shared);
        let Some(err) = err else { return };
        // Lost the connection: forget everything (including pending lookups) and start over.
        let mut s = shared.lock();
        s.cache.clear();
        s.link = Link::Connecting(err);
        drop(s);
        if wait_or_quit(&rx, RETRY) {
            return;
        }
    }
}

/// Answer lookups over one connection. Returns the error that ended it, or `None` to quit.
fn serve(conn: &mut Conn, rx: &Receiver<(String, &'static str, f64)>, shared: &Mutex<Shared>) -> Option<String> {
    let mut rev = String::new();
    let mut last_rev = Instant::now() - REV_INTERVAL;
    loop {
        if last_rev.elapsed() >= REV_INTERVAL {
            last_rev = Instant::now();
            match conn.ask("REV") {
                Ok(r) => {
                    if r != rev {
                        if !rev.is_empty() {
                            // The log changed: answers may be stale. Keep pending entries so
                            // queued lookups still land; drop the rest to be asked again.
                            shared.lock().cache.retain(|_, e| *e == Entry::Pending);
                        }
                        rev = r;
                    }
                }
                Err(e) => return Some(e),
            }
        }
        let (call, band, hz) = match rx.recv_timeout(REV_INTERVAL) {
            Ok(req) => req,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return None,
        };
        match conn.ask(&format!("CHECK {call} {hz:.0} {MODE}")) {
            Ok(reply) => {
                let mut s = shared.lock();
                match parse_reply(&reply) {
                    Some(w) => {
                        s.cache.insert((call, band), Entry::Known(w));
                    }
                    // e.g. "ERR …": leave it unknown (shown red) rather than asking forever.
                    None => {
                        s.cache.insert((call, band), Entry::Known(Worked::Worked));
                    }
                }
            }
            Err(e) => return Some(e),
        }
    }
}

/// Sleep `d` unless the connection was turned off meanwhile. True to quit.
fn wait_or_quit(rx: &Receiver<(String, &'static str, f64)>, d: Duration) -> bool {
    let until = Instant::now() + d;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        match rx.recv_timeout(left) {
            Ok(_) => {} // lookups made while disconnected are dropped; they'll be asked again
            Err(RecvTimeoutError::Timeout) => return false,
            Err(RecvTimeoutError::Disconnected) => return true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn bands() {
        assert_eq!(band_for(14_025_000.0), Some("20m"));
        assert_eq!(band_for(7_030_500.0), Some("40m"));
        assert_eq!(band_for(1_830_000.0), Some("160m"));
        assert_eq!(band_for(11_000_000.0), None);
    }

    #[test]
    fn replies() {
        assert_eq!(parse_reply("NEW W1AW 20m CW"), Some(Worked::New));
        assert_eq!(parse_reply("WORKED W1AW 20m CW"), Some(Worked::Worked));
        assert_eq!(parse_reply("ERR no log open"), None);
        assert_eq!(parse_reply(""), None);
    }

    /// A stand-in logger: K1ABC is worked on 20m; the log "changes" when `logged` is set.
    fn fake_logger(logged: Arc<Mutex<bool>>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let logged = logged.clone();
                std::thread::spawn(move || {
                    let mut out = stream.try_clone().unwrap();
                    for line in BufReader::new(stream).lines() {
                        let Ok(line) = line else { return };
                        let p: Vec<&str> = line.split_whitespace().collect();
                        let reply = match p.first().copied() {
                            Some("HELLO") => "PARTYHAMS 1 test W7ABC".to_string(),
                            Some("REV") => format!("REV {}", *logged.lock() as u8),
                            Some("CHECK") => {
                                let worked = (p[1] == "K1ABC" || (p[1] == "W1AW" && *logged.lock()))
                                    && band_for(p[2].parse().unwrap()) == Some("20m");
                                format!("{} {} 20m CW", if worked { "WORKED" } else { "NEW" }, p[1])
                            }
                            _ => "ERR".to_string(),
                        };
                        if out.write_all(format!("{reply}\n").as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        port
    }

    fn wait_for(ph: &PartyHams, call: &str, hz: f64, want: Worked) {
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if ph.status(call, hz) == Some(want) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("{call} never became {want:?} (link {:?})", ph.link());
    }

    #[test]
    fn looks_up_calls_and_follows_log_changes() {
        let logged = Arc::new(Mutex::new(false));
        let port = fake_logger(logged.clone());
        let mut ph = PartyHams::default();
        ph.configure(true, "127.0.0.1", port);
        wait_for(&ph, "K1ABC", 14_025_000.0, Worked::Worked);
        assert_eq!(ph.link(), Link::Connected("test W7ABC".into()));
        wait_for(&ph, "W1AW", 14_025_000.0, Worked::New);
        wait_for(&ph, "K1ABC", 7_025_000.0, Worked::New); // another band
        assert!(ph.is_new("W1AW", 14_025_000.0));
        // W1AW gets logged: the revision moves, the cache empties, and the answer changes.
        *logged.lock() = true;
        wait_for(&ph, "W1AW", 14_025_000.0, Worked::Worked);
        ph.configure(false, "127.0.0.1", port);
        assert_eq!(ph.status("K1ABC", 14_025_000.0), None);
        assert_eq!(ph.link(), Link::Off);
    }

    #[test]
    fn reports_an_unreachable_logger() {
        // Bind then drop, so nothing is listening on the port.
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut ph = PartyHams::default();
        ph.configure(true, "127.0.0.1", port);
        let until = Instant::now() + Duration::from_secs(5);
        while !matches!(ph.link(), Link::Connecting(ref e) if !e.is_empty()) {
            assert!(Instant::now() < until, "no connection error reported");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(ph.status("W1AW", 14_025_000.0), None);
    }
}
