//! PTT over TCI (Transceiver Control Interface), the WebSocket protocol of wfview and
//! ExpertSDR: `trx:0,true;` keys transceiver 0 and `trx:0,false;` unkeys it.
//!
//! - **Confirmed by a report.** `set` succeeds only when the server reports `trx:0,STATE`
//!   with the asked-for state within `Timing::confirm`. Any such report counts, including
//!   the one in the connect burst. A server may report only changes, so an unkey is
//!   confirmed at once when the last known state is off. A key always waits for a report.
//! - **One I/O thread owns the socket.** A sync WebSocket cannot be split into read and
//!   write halves. The thread polls a non-blocking socket, so pings are answered between
//!   commands. (On Windows a timed-out socket read can leave the next read failing with
//!   os error 997, so no read timeout is used after the handshake.) Commands carry a
//!   sequence number, so a late answer to an older command is dropped.
//! - **Late key.** A `trx:0,true` report while the last command asked for off is unkeyed
//!   at once, and the state counts as unknown until the next report.
//! - **Reconnect** in the background, with backoff from 100 ms to `Timing::max_backoff`,
//!   reset when a report confirms a command. A key while disconnected fails until the next
//!   attempt is due. An unkey always tries to connect at once, and an unkey that failed is
//!   sent again on every background reconnect until a command replaces it.
//! - **Not known:** whether the server unkeys when the socket closes. Treat this PTT as
//!   latching: set the rig's time-out timer.
//!
//! The TCI port has no authentication, and `trx:0,true;` keys the rig. Firewall it.

use std::io;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tungstenite::handshake::HandshakeError;
use tungstenite::{Message, WebSocket};

use crate::Ptt;

/// wfview's default TCI port, on this computer.
pub const DEFAULT_ADDR: &str = "127.0.0.1:50001";

const MIN_BACKOFF: Duration = Duration::from_millis(100);
/// How long the I/O thread waits for a command before it polls the socket again.
const POLL: Duration = Duration::from_millis(5);

type Ws = WebSocket<TcpStream>;
type Reply = (u64, Result<(), String>);

fn err(msg: String) -> io::Error {
    io::Error::other(msg)
}

/// Time limits. The defaults suit a real server; tests shorten them.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// The whole connect attempt: TCP connect and WebSocket handshake.
    pub connect: Duration,
    /// How long a command waits for the `trx` report that confirms it.
    pub confirm: Duration,
    /// Longest wait between reconnect attempts.
    pub max_backoff: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(2),
            confirm: Duration::from_millis(500),
            max_backoff: Duration::from_secs(1),
        }
    }
}

struct Cmd {
    seq: u64,
    on: bool,
}

/// PTT through a TCI server. See the module docs.
pub struct TciPtt {
    addr: String,
    timing: Timing,
    seq: u64,
    cmds: Option<Sender<Cmd>>,
    replies: Receiver<Reply>,
    thread: Option<JoinHandle<()>>,
}

impl TciPtt {
    /// Connect to the TCI server at `addr` (`host:port`). The radio's state is not changed.
    pub fn open(addr: &str) -> io::Result<Self> {
        Self::open_with(addr, Timing::default())
    }

    pub fn open_with(addr: &str, timing: Timing) -> io::Result<Self> {
        if addr.is_empty() {
            return Err(err("no TCI address; use tci or tci:<host>:<port>".into()));
        }
        let addrs = resolve(addr)?;
        let ws = connect(addr, &addrs, timing)?;
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (reply_tx, replies) = mpsc::channel();
        let worker = Worker {
            addr: addr.to_string(),
            addrs,
            timing,
            ws: Some(ws),
            known: None,
            want: None,
            pending: None,
            backoff: MIN_BACKOFF,
            next_try: Instant::now(),
            last_err: String::new(),
            replies: reply_tx,
        };
        let thread = std::thread::Builder::new().name("tci-ptt".into()).spawn(move || worker.run(cmd_rx))?;
        Ok(Self { addr: addr.to_string(), timing, seq: 0, cmds: Some(cmd_tx), replies, thread: Some(thread) })
    }
}

impl Ptt for TciPtt {
    fn set(&mut self, on: bool) -> io::Result<()> {
        self.seq += 1;
        let seq = self.seq;
        let stopped = || err(format!("TCI PTT at {}: I/O thread stopped", self.addr));
        self.cmds.as_ref().ok_or_else(stopped)?.send(Cmd { seq, on }).map_err(|_| stopped())?;
        // The thread always answers, at worst after a background connect attempt that was
        // already running, a connect attempt of its own and the confirm time.
        let deadline = Instant::now() + self.timing.connect * 2 + self.timing.confirm + Duration::from_secs(1);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.replies.recv_timeout(left) {
                Ok((s, r)) if s == seq => return r.map_err(err),
                Ok(_) => continue, // answer to an older command
                Err(_) => return Err(err(format!("TCI PTT at {}: no answer from the I/O thread", self.addr))),
            }
        }
    }

    fn describe(&self) -> String {
        format!("TCI at ws://{}/", self.addr)
    }
}

impl Drop for TciPtt {
    fn drop(&mut self) {
        let _ = self.set(false);
        self.cmds = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn resolve(addr: &str) -> io::Result<Vec<SocketAddr>> {
    let addrs: Vec<SocketAddr> = addr.to_socket_addrs().map_err(|e| err(format!("TCI address {addr}: {e}")))?.collect();
    if addrs.is_empty() {
        return Err(err(format!("TCI address {addr} resolves to nothing")));
    }
    Ok(addrs)
}

/// TCP connect and handshake within `timing.connect`. The socket is then non-blocking.
fn connect(addr: &str, addrs: &[SocketAddr], timing: Timing) -> io::Result<Ws> {
    let deadline = Instant::now() + timing.connect;
    let left = || {
        let d = deadline.saturating_duration_since(Instant::now());
        if d.is_zero() {
            Err(err(format!("TCI {addr}: no answer within {:.1} s", timing.connect.as_secs_f32())))
        } else {
            Ok(d)
        }
    };
    let mut last = err(format!("TCI address {addr} resolves to nothing"));
    let mut tcp = None;
    for sa in addrs {
        match TcpStream::connect_timeout(sa, left()?) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last = err(format!("cannot reach the TCI server at {addr}: {e}")),
        }
    }
    let tcp = tcp.ok_or(last)?;
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(left()?))?;
    tcp.set_write_timeout(Some(left()?))?;
    let mut hs = tungstenite::client(format!("ws://{addr}/"), tcp);
    let ws = loop {
        match hs {
            Ok((ws, _)) => break ws,
            Err(HandshakeError::Interrupted(mid)) => {
                mid.get_ref().get_ref().set_read_timeout(Some(left()?))?;
                hs = mid.handshake();
            }
            Err(HandshakeError::Failure(e)) => return Err(err(format!("TCI handshake with {addr}: {e}"))),
        }
    };
    ws.get_ref().set_read_timeout(None)?;
    ws.get_ref().set_write_timeout(None)?;
    ws.get_ref().set_nonblocking(true)?;
    Ok(ws)
}

fn would_block(e: &tungstenite::Error) -> bool {
    matches!(e, tungstenite::Error::Io(e) if e.kind() == io::ErrorKind::WouldBlock)
}

/// The `trx` states for transceiver 0 in one text frame, in order. Frames may hold
/// several `;`-terminated commands.
fn trx_reports(text: &str) -> Vec<bool> {
    let mut out = Vec::new();
    for cmd in text.split(';') {
        let cmd = cmd.trim();
        let Some((name, args)) = cmd.split_once(':') else { continue };
        if !name.trim().eq_ignore_ascii_case("trx") {
            continue;
        }
        let mut args = args.split(',').map(str::trim);
        if args.next() != Some("0") {
            continue;
        }
        match args.next() {
            Some(a) if a.eq_ignore_ascii_case("true") => out.push(true),
            Some(a) if a.eq_ignore_ascii_case("false") => out.push(false),
            _ => {}
        }
    }
    out
}

struct Pending {
    seq: u64,
    on: bool,
    deadline: Instant,
}

struct Worker {
    addr: String,
    addrs: Vec<SocketAddr>,
    timing: Timing,
    ws: Option<Ws>,
    /// Last reported state of transceiver 0, if known.
    known: Option<bool>,
    /// What the last command asked for.
    want: Option<bool>,
    pending: Option<Pending>,
    backoff: Duration,
    next_try: Instant,
    last_err: String,
    replies: Sender<Reply>,
}

impl Worker {
    fn run(mut self, cmds: Receiver<Cmd>) {
        loop {
            match cmds.recv_timeout(POLL) {
                Ok(c) => self.command(c),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.poll_socket();
            self.expire();
            if self.ws.is_none() && Instant::now() >= self.next_try {
                self.reconnect();
                // An unkey that failed while the connection was down is sent again.
                if self.ws.is_some() && self.want == Some(false) {
                    let _ = self.send("trx:0,false;");
                }
            }
        }
        // Blocking with a short limit, so the Close frame is not dropped on WouldBlock.
        if let Some(mut ws) = self.ws.take() {
            let _ = ws.get_ref().set_nonblocking(false);
            let _ = ws.get_ref().set_write_timeout(Some(Duration::from_millis(200)));
            let _ = ws.close(None);
            let _ = ws.flush();
        }
    }

    fn reply(&self, seq: u64, r: Result<(), String>) {
        let _ = self.replies.send((seq, r));
    }

    fn command(&mut self, c: Cmd) {
        if let Some(p) = self.pending.take() {
            self.reply(p.seq, Err("replaced by a newer PTT command".into()));
        }
        // An unkey counts as wanted even if it cannot be sent now, so that a reconnect sends
        // it again. A key counts only once it is sent.
        if !c.on {
            self.want = Some(false);
        }
        if self.ws.is_none() {
            // An unkey always tries; a key waits for the backoff.
            if c.on && Instant::now() < self.next_try {
                self.reply(c.seq, Err(format!("TCI {}: not connected ({})", self.addr, self.last_err)));
                return;
            }
            self.reconnect();
            if self.ws.is_none() {
                self.reply(c.seq, Err(self.last_err.clone()));
                return;
            }
        }
        if let Err(e) = self.send(&format!("trx:0,{};", c.on)) {
            self.reply(c.seq, Err(e));
            return;
        }
        self.want = Some(c.on);
        if !c.on && self.known == Some(false) {
            self.reply(c.seq, Ok(()));
            return;
        }
        self.pending = Some(Pending { seq: c.seq, on: c.on, deadline: Instant::now() + self.timing.confirm });
    }

    /// Queue a text frame. On a non-blocking socket a send that would block stays
    /// buffered, and `poll_socket` flushes it.
    fn send(&mut self, text: &str) -> Result<(), String> {
        let Some(ws) = self.ws.as_mut() else {
            return Err(format!("TCI {}: not connected", self.addr));
        };
        match ws.send(Message::text(text)) {
            Ok(()) => Ok(()),
            Err(e) if would_block(&e) => Ok(()),
            Err(e) => {
                let msg = format!("TCI {}: {e}", self.addr);
                self.lost(&msg);
                Err(msg)
            }
        }
    }

    fn poll_socket(&mut self) {
        loop {
            let Some(ws) = self.ws.as_mut() else { return };
            match ws.read() {
                Ok(Message::Text(t)) => {
                    for state in trx_reports(t.as_str()) {
                        self.report(state);
                    }
                }
                Ok(_) => {} // binary audio, pings (answered by tungstenite), pongs, close
                Err(e) if would_block(&e) => break,
                Err(e) => {
                    let msg = format!("TCI {}: {e}", self.addr);
                    self.lost(&msg);
                    return;
                }
            }
        }
        // Send pongs and frames that a full socket buffer held back.
        if let Some(ws) = self.ws.as_mut() {
            match ws.flush() {
                Err(e) if !would_block(&e) => {
                    let msg = format!("TCI {}: {e}", self.addr);
                    self.lost(&msg);
                }
                _ => {}
            }
        }
    }

    fn report(&mut self, state: bool) {
        self.known = Some(state);
        if let Some(p) = &self.pending {
            if p.on == state {
                let seq = p.seq;
                self.pending = None;
                // A server that confirms commands is healthy; one that only sends its
                // connect burst and closes keeps backing off.
                self.backoff = MIN_BACKOFF;
                self.reply(seq, Ok(()));
                return;
            }
        }
        if state && self.want == Some(false) {
            eprintln!("TCI {}: transceiver reports keyed after an unkey; unkeying again", self.addr);
            self.known = None;
            let _ = self.send("trx:0,false;");
        }
    }

    fn expire(&mut self) {
        if let Some(p) = &self.pending {
            if Instant::now() >= p.deadline {
                let (seq, on) = (p.seq, p.on);
                self.pending = None;
                let ms = self.timing.confirm.as_millis();
                self.reply(seq, Err(format!("TCI {}: no trx:0,{on} report within {ms} ms", self.addr)));
            }
        }
    }

    fn reconnect(&mut self) {
        match connect(&self.addr, &self.addrs, self.timing) {
            Ok(ws) => {
                if !self.last_err.is_empty() {
                    eprintln!("TCI PTT at {} connected again", self.addr);
                    self.last_err.clear();
                }
                self.ws = Some(ws);
                self.known = None;
            }
            Err(e) => self.failed(e.to_string()),
        }
    }

    fn lost(&mut self, why: &str) {
        self.ws = None;
        self.known = None;
        if let Some(p) = self.pending.take() {
            self.reply(p.seq, Err(format!("{why} (connection lost)")));
        }
        self.failed(why.to_string());
    }

    /// Log a new kind of failure and push the next attempt back.
    fn failed(&mut self, msg: String) {
        if msg != self.last_err {
            eprintln!("TCI PTT: {msg}; reconnecting");
            self.last_err = msg;
        }
        self.next_try = Instant::now() + self.backoff;
        self.backoff = (self.backoff * 2).min(self.timing.max_backoff);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    type Log = Arc<Mutex<Vec<String>>>;

    fn fast() -> Timing {
        Timing {
            connect: Duration::from_millis(300),
            confirm: Duration::from_millis(200),
            max_backoff: Duration::from_millis(200),
        }
    }

    /// A fake TCI server. `script` runs on its own thread for each accepted connection,
    /// with the connection's index.
    fn server(script: impl Fn(usize, Ws) + Send + Sync + 'static) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let count = Arc::new(AtomicUsize::new(0));
        let script = Arc::new(script);
        let n = count.clone();
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let Ok(s) = s else { return };
                let i = n.fetch_add(1, Ordering::SeqCst);
                let script = script.clone();
                std::thread::spawn(move || {
                    if let Ok(ws) = tungstenite::accept(s) {
                        script(i, ws)
                    }
                });
            }
        });
        (addr, count)
    }

    /// Next text frame, or `None` on close or after `wait`.
    fn next_text(ws: &mut Ws, wait: Duration) -> Option<String> {
        ws.get_ref().set_read_timeout(Some(wait)).unwrap();
        loop {
            match ws.read() {
                Ok(Message::Text(t)) => return Some(t.to_string()),
                Ok(_) => {}
                Err(_) => return None,
            }
        }
    }

    fn say(ws: &mut Ws, text: &str) {
        ws.send(Message::text(text)).unwrap();
    }

    /// wfview's connect burst: several commands in one frame, transceiver 0 off.
    fn burst(ws: &mut Ws) {
        say(ws, "protocol:ExpertSDR3,1.9;trx_count:1;trx:0,false;ready;");
    }

    /// Echo every `trx` command back as a report, and log it.
    fn echo(mut ws: Ws, log: &Log) {
        while let Some(t) = next_text(&mut ws, Duration::from_secs(10)) {
            log.lock().unwrap().push(t.clone());
            if t.starts_with("trx:") {
                say(&mut ws, &t);
            }
        }
    }

    /// Open as `crate::open` does: connect, then confirm an unkey.
    fn open(addr: &str) -> io::Result<TciPtt> {
        let mut p = TciPtt::open_with(addr, fast())?;
        p.set(false)?;
        Ok(p)
    }

    fn cmds(log: &Log) -> Vec<String> {
        log.lock().unwrap().clone()
    }

    #[test]
    fn reports_in_a_frame() {
        assert_eq!(trx_reports("vfo:0,0,14074000;TRX:0,true;trx:1,false;trx:0, False ;trx:0;"), vec![true, false]);
        assert!(trx_reports("trx_count:1;ready;").is_empty());
    }

    #[test]
    fn echo_server_keys_and_unkeys() {
        let log: Log = Default::default();
        let l = log.clone();
        let (addr, _) = server(move |_, mut ws| {
            burst(&mut ws);
            echo(ws, &l);
        });
        {
            let mut p = open(&addr).unwrap();
            assert_eq!(p.describe(), format!("TCI at ws://{addr}/"));
            p.set(true).unwrap();
            p.set(false).unwrap();
        } // drop unkeys
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(cmds(&log), vec!["trx:0,false;", "trx:0,true;", "trx:0,false;", "trx:0,false;"]);
    }

    #[test]
    fn server_that_reports_only_changes() {
        let (addr, _) = server(|_, mut ws| {
            burst(&mut ws);
            let mut state = false;
            while let Some(t) = next_text(&mut ws, Duration::from_secs(10)) {
                let on = t == "trx:0,true;";
                if on != state {
                    state = on;
                    say(&mut ws, &t);
                }
            }
        });
        let mut p = open(&addr).unwrap();
        p.set(true).unwrap();
        p.set(false).unwrap();
        // Already off and the server stays silent: confirmed from the known state.
        let t = Instant::now();
        p.set(false).unwrap();
        assert!(t.elapsed() < Duration::from_millis(100), "{:?}", t.elapsed());
    }

    #[test]
    fn burst_confirms_an_unkey_but_not_a_key() {
        let (addr, _) = server(|_, mut ws| {
            burst(&mut ws);
            while next_text(&mut ws, Duration::from_secs(10)).is_some() {}
        });
        let mut p = open(&addr).unwrap();
        let t = Instant::now();
        let e = p.set(true).unwrap_err().to_string();
        assert!(e.contains("no trx:0,true report"), "{e}");
        assert!(t.elapsed() >= fast().confirm, "{:?}", t.elapsed());
    }

    #[test]
    fn silent_server_fails_the_open() {
        let (addr, _) = server(|_, mut ws| while next_text(&mut ws, Duration::from_secs(10)).is_some() {});
        let e = open(&addr).err().unwrap().to_string();
        assert!(e.contains("no trx:0,false report"), "{e}");
    }

    #[test]
    fn other_transceivers_are_ignored() {
        let log: Log = Default::default();
        let l = log.clone();
        let (addr, _) = server(move |_, mut ws| {
            burst(&mut ws);
            while let Some(t) = next_text(&mut ws, Duration::from_secs(10)) {
                let n = {
                    let mut l = l.lock().unwrap();
                    l.push(t.clone());
                    l.len()
                };
                say(&mut ws, &t.replace("trx:0", "trx:1"));
                if n == 3 {
                    say(&mut ws, "trx:1,true;");
                }
            }
        });
        let mut p = open(&addr).unwrap();
        assert!(p.set(true).is_err());
        // trx:1,true after our unkey (the 3rd command) is not a late key of transceiver 0.
        p.set(false).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(cmds(&log), vec!["trx:0,false;", "trx:0,true;", "trx:0,false;"]);
    }

    #[test]
    fn late_key_is_unkeyed() {
        let log: Log = Default::default();
        let l = log.clone();
        let (addr, _) = server(move |_, mut ws| {
            burst(&mut ws);
            while let Some(t) = next_text(&mut ws, Duration::from_secs(10)) {
                let n = {
                    let mut l = l.lock().unwrap();
                    l.push(t.clone());
                    l.len()
                };
                say(&mut ws, &t);
                if n == 3 {
                    // key, unkey, then the rig reports keyed again
                    say(&mut ws, "trx:0,true;");
                }
            }
        });
        let mut p = open(&addr).unwrap();
        p.set(true).unwrap();
        p.set(false).unwrap();
        let t = Instant::now();
        while cmds(&log).len() < 4 && t.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(cmds(&log), vec!["trx:0,false;", "trx:0,true;", "trx:0,false;", "trx:0,false;"]);
    }

    #[test]
    fn closing_server_reconnects() {
        let log: Log = Default::default();
        let l = log.clone();
        let (addr, count) = server(move |i, mut ws| {
            burst(&mut ws);
            if i == 0 {
                let t = next_text(&mut ws, Duration::from_secs(10)).unwrap();
                say(&mut ws, &t);
                let _ = ws.close(None);
                let _ = ws.flush();
                return;
            }
            echo(ws, &l);
        });
        let mut p = open(&addr).unwrap();
        // Loss is seen within a poll; the reconnect follows after the first backoff.
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(count.load(Ordering::SeqCst), 2);
        p.set(true).unwrap();
        p.set(false).unwrap();
        // The reconnect repeats the last unkey, as it cannot know whether the rig heard it.
        assert_eq!(cmds(&log), vec!["trx:0,false;", "trx:0,true;", "trx:0,false;"]);
    }

    #[test]
    fn key_while_disconnected_fails_and_unkey_connects() {
        let (addr, count) = server(|i, mut ws| {
            if i == 0 {
                burst(&mut ws);
                let t = next_text(&mut ws, Duration::from_secs(10)).unwrap();
                say(&mut ws, &t);
                let _ = ws.close(None);
                let _ = ws.flush();
                return;
            }
            // Later connections close at once, so the backoff grows.
            let _ = ws.close(None);
            let _ = ws.flush();
        });
        let timing = Timing { max_backoff: Duration::from_secs(1), ..fast() };
        let mut p = TciPtt::open_with(&addr, timing).unwrap();
        p.set(false).unwrap();
        // Attempts after about 100, 300, 700 and 1500 ms: 4 connections by 1.2 s, not 12.
        std::thread::sleep(Duration::from_millis(1200));
        let n = count.load(Ordering::SeqCst);
        assert!((3..=5).contains(&n), "{n} connections");
        // The next attempt is about 300 ms away: a key fails without connecting.
        let e = p.set(true).unwrap_err().to_string();
        assert!(e.contains("not connected"), "{e}");
        assert_eq!(count.load(Ordering::SeqCst), n);
        // An unkey connects at once (and fails, as the server closes).
        let _ = p.set(false);
        assert_eq!(count.load(Ordering::SeqCst), n + 1);
    }

    #[test]
    fn failed_unkey_is_sent_again_after_a_reconnect() {
        let log: Log = Default::default();
        let l = log.clone();
        let (addr, _) = server(move |i, mut ws| match i {
            // Confirms the open's unkey and a key, then goes away.
            0 => {
                burst(&mut ws);
                for _ in 0..2 {
                    let t = next_text(&mut ws, Duration::from_secs(10)).unwrap();
                    say(&mut ws, &t);
                }
                let _ = ws.close(None);
                let _ = ws.flush();
            }
            // Closes at once, so the unkey fails.
            1 => {
                let _ = ws.close(None);
                let _ = ws.flush();
            }
            // No connect burst, so no trx report can trigger a late-key unkey.
            _ => echo(ws, &l),
        });
        let mut p = open(&addr).unwrap();
        p.set(true).unwrap();
        // Wait until the loss is seen, so the unkey has to connect.
        std::thread::sleep(Duration::from_millis(50));
        assert!(p.set(false).is_err());
        let t = Instant::now();
        while cmds(&log).is_empty() && t.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(cmds(&log), vec!["trx:0,false;"]);
    }

    #[test]
    fn pings_are_answered_while_idle() {
        let (tx, rx) = mpsc::channel();
        let (addr, _) = server(move |_, mut ws| {
            burst(&mut ws);
            let t = next_text(&mut ws, Duration::from_secs(10)).unwrap();
            say(&mut ws, &t);
            ws.send(Message::Ping(b"hi".to_vec().into())).unwrap();
            ws.get_ref().set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            let pong = loop {
                match ws.read() {
                    Ok(Message::Pong(p)) => break Some(p.to_vec()),
                    Ok(_) => {}
                    Err(_) => break None,
                }
            };
            tx.send(pong).unwrap();
        });
        let _p = open(&addr).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), Some(b"hi".to_vec()));
    }

    #[test]
    fn hung_handshake_and_refused_connect() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let hold = std::thread::spawn(move || listener.accept().map(|(s, _)| s));
        let t = Instant::now();
        let e = TciPtt::open_with(&addr, fast()).err().unwrap().to_string();
        assert!(e.contains("no answer") || e.contains("handshake"), "{e}");
        assert!(t.elapsed() < Duration::from_millis(600), "{:?}", t.elapsed());
        drop(hold);

        let e = TciPtt::open_with("127.0.0.1:1", fast()).err().unwrap().to_string();
        assert!(e.contains("cannot reach") || e.contains("no answer"), "{e}");
        assert!(TciPtt::open_with("", fast()).is_err());
    }
}
