//! Other programs on this computer (loggers, WSJT-X, GridTracker) can read and set the
//! station as Hamlib's "NET rigctl" (rigctld's protocol). Only this computer can connect,
//! and keying works only while the operator has TX enabled.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub const PORT: u16 = 4532;
/// Frequencies taken (downlink, Hz): the transponder and a little around it.
const RANGE_HZ: (f64, f64) = (10_489.4e6, 10_490.1e6);
const MAX_CLIENTS: usize = 8;
const MAX_LINE: usize = 256;

/// Hamlib's error codes.
const INVALID: i32 = -1;
const REJECTED: i32 = -9;
const NOT_AVAILABLE: i32 = -11;

/// The station as the other programs see it: frequencies on the downlink.
#[derive(Clone, Debug, PartialEq)]
pub struct RigState {
    pub rx_hz: f64,
    pub tx_hz: f64,
    pub split: bool,
    /// Hamlib's name: "USB", "CW", "PKTUSB".
    pub mode: &'static str,
    pub width_hz: f64,
    /// On the air, or asked to be.
    pub ptt: bool,
    /// Whether keying is accepted (TX enabled, a voice mode).
    pub can_key: bool,
    /// Signal over S9 (dB).
    pub over_s9_db: f32,
}

impl Default for RigState {
    fn default() -> Self {
        Self { rx_hz: 10_489.725e6, tx_hz: 10_489.725e6, split: false, mode: "USB", width_hz: 2_400.0, ptt: false, can_key: false, over_s9_db: -54.0 }
    }
}

/// What a program asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RigCommand {
    Rx(f64),
    Tx(f64),
    Split(bool),
    /// Mode, and the filter's width if given (Hz).
    Mode(&'static str, Option<f64>),
    Ptt(bool),
}

#[derive(Default)]
struct Shared {
    state: RigState,
    commands: Vec<RigCommand>,
}

/// The running server; dropping it ends it and its connections.
pub struct Rigctl {
    shared: Arc<Mutex<Shared>>,
    clients: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    pub port: u16,
}

impl Rigctl {
    /// `notify` is called when there is a command to take.
    pub fn start(port: u16, notify: impl Fn() + Send + Sync + 'static) -> Result<Self, String> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).map_err(|e| format!("rigctld {port}: {e}"))?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_or(port, |a| a.port());
        let me = Self { shared: Arc::default(), clients: Arc::default(), stop: Arc::default(), port };
        let (shared, clients, stop) = (me.shared.clone(), me.clients.clone(), me.stop.clone());
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(notify);
        thread::Builder::new()
            .name("rigctld".into())
            .spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let Ok((stream, _)) = listener.accept() else {
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    };
                    if clients.load(Ordering::Relaxed) >= MAX_CLIENTS {
                        continue;
                    }
                    clients.fetch_add(1, Ordering::Relaxed);
                    let (shared, count, stop, notify) = (shared.clone(), clients.clone(), stop.clone(), notify.clone());
                    let started = thread::Builder::new().name("rigctld client".into()).spawn(move || {
                        let keyed = serve(stream, &shared, &stop, &*notify);
                        // Gone while transmitting: the transmitter goes off.
                        if keyed {
                            let mut s = shared.lock().unwrap();
                            s.state.ptt = false;
                            s.commands.push(RigCommand::Ptt(false));
                            drop(s);
                            notify();
                        }
                        count.fetch_sub(1, Ordering::Relaxed);
                    });
                    if started.is_err() {
                        clients.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(me)
    }

    pub fn clients(&self) -> usize {
        self.clients.load(Ordering::Relaxed)
    }

    pub fn take(&self) -> Vec<RigCommand> {
        std::mem::take(&mut self.shared.lock().unwrap().commands)
    }

    /// The station as it is now. A command not taken yet is already in what the programs
    /// read, and stays so.
    pub fn publish(&self, state: RigState) {
        let mut s = self.shared.lock().unwrap();
        if s.commands.is_empty() {
            s.state = state;
        }
    }
}

impl Drop for Rigctl {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Serves a connection to its end; true if it left the transmitter keyed.
fn serve(mut stream: TcpStream, shared: &Mutex<Shared>, stop: &AtomicBool, notify: &dyn Fn()) -> bool {
    let mut keyed = false;
    // Windows hands the listener's non-blocking mode on.
    if stream.set_nonblocking(false).and_then(|_| stream.set_read_timeout(Some(Duration::from_millis(200)))).is_err() {
        return false;
    }
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_nodelay(true);
    let mut on_b = false;
    let mut line = Vec::new();
    let mut buf = [0u8; 512];
    while !stop.load(Ordering::Relaxed) {
        let n = match stream.read(&mut buf) {
            Ok(0) => return keyed,
            Ok(n) => n,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(_) => return keyed,
        };
        for &b in &buf[..n] {
            if b != b'\n' {
                line.push(b);
                if line.len() > MAX_LINE {
                    return keyed;
                }
                continue;
            }
            let text = String::from_utf8_lossy(&line).trim().to_string();
            line.clear();
            // A web page in the browser could reach this port too: nothing of it is
            // looked at.
            if text.contains("HTTP/") {
                return keyed;
            }
            if text.is_empty() {
                continue;
            }
            let (answer, command) = {
                let mut s = shared.lock().unwrap();
                let (answer, command) = handle(&text, &mut s.state, &mut on_b);
                s.commands.extend(command);
                (answer, command)
            };
            if let Some(c) = command {
                if let RigCommand::Ptt(on) = c {
                    keyed = on;
                }
                notify();
            }
            let Some(answer) = answer else { return keyed };
            if stream.write_all(answer.as_bytes()).is_err() {
                return keyed;
            }
        }
    }
    keyed
}

/// Long and short names of the commands known.
const NAMES: [(char, &str); 22] = [
    ('f', "get_freq"),
    ('F', "set_freq"),
    ('m', "get_mode"),
    ('M', "set_mode"),
    ('v', "get_vfo"),
    ('V', "set_vfo"),
    ('s', "get_split_vfo"),
    ('S', "set_split_vfo"),
    ('i', "get_split_freq"),
    ('I', "set_split_freq"),
    ('x', "get_split_mode"),
    ('X', "set_split_mode"),
    ('t', "get_ptt"),
    ('T', "set_ptt"),
    ('l', "get_level"),
    ('_', "get_info"),
    ('q', "quit"),
    ('1', "dump_caps"),
    ('\u{8f}', "dump_state"),
    ('\u{f0}', "chk_vfo"),
    ('\u{88}', "get_powerstat"),
    ('\u{a3}', "get_lock_mode"),
];

/// Answers one line (None: the connection is to be closed) and tells what it asks for;
/// the state is what it will be then. `on_b`: the connection is on VFO B, the transmit
/// one (Hamlib goes there to set the frequency of a split).
fn handle(line: &str, s: &mut RigState, on_b: &mut bool) -> (Option<String>, Option<RigCommand>) {
    // "+f": the answer with the fields' names.
    let (extended, rest) = match line.strip_prefix('+') {
        Some(r) => (true, r.trim_start()),
        None => (false, line),
    };
    let (name, args) = if let Some(long) = rest.strip_prefix('\\') {
        let (name, args) = long.split_once(char::is_whitespace).unwrap_or((long, ""));
        (NAMES.iter().find(|n| n.1 == name).map(|n| n.1), args)
    } else {
        let c = rest.chars().next().unwrap_or(' ');
        (NAMES.iter().find(|n| n.0 == c && c.is_ascii()).map(|n| n.1), &rest[c.len_utf8().min(rest.len())..])
    };
    let args: Vec<&str> = args.split_whitespace().collect();
    let arg = |i: usize| args.get(i).copied().unwrap_or("");
    let freq = |t: &str| t.parse::<f64>().ok().filter(|f| (RANGE_HZ.0..=RANGE_HZ.1).contains(f));
    // Values with their names, or an error.
    let get = |fields: &[(&str, String)]| Ok((fields.iter().map(|(n, v)| (n.to_string(), v.clone())).collect::<Vec<_>>(), None));
    let set = |c: Option<RigCommand>| Ok((Vec::new(), c));
    let Some(name) = name else { return (Some(format!("RPRT {NOT_AVAILABLE}\n")), None) };
    let result: Result<(Vec<(String, String)>, Option<RigCommand>), i32> = match name {
        "quit" => return (None, None),
        "dump_state" => return (Some(DUMP_STATE.to_string()), None),
        "chk_vfo" => return (Some("0\n".to_string()), None),
        "get_freq" => get(&[("Frequency", format!("{:.0}", if *on_b { s.tx_hz } else { s.rx_hz }))]),
        "get_split_freq" => get(&[("TX Frequency", format!("{:.0}", s.tx_hz))]),
        "get_mode" => get(&[("Mode", s.mode.to_string()), ("Passband", format!("{:.0}", s.width_hz))]),
        "get_split_mode" => get(&[("TX Mode", s.mode.to_string()), ("TX Passband", format!("{:.0}", s.width_hz))]),
        "get_vfo" => get(&[("VFO", if *on_b { "VFOB" } else { "VFOA" }.to_string())]),
        "get_split_vfo" => get(&[("Split", (s.split as u8).to_string()), ("TX VFO", if s.split { "VFOB" } else { "VFOA" }.to_string())]),
        "get_ptt" => get(&[("PTT", (s.ptt as u8).to_string())]),
        "get_info" => get(&[("Info", "QO-ALL".to_string())]),
        "get_powerstat" => get(&[("Power Status", "1".to_string())]),
        "get_lock_mode" => get(&[("Locked", "0".to_string())]),
        "get_level" if arg(0) == "STRENGTH" => get(&[("Level Value", format!("{:.0}", s.over_s9_db))]),
        "set_freq" | "set_split_freq" if name == "set_split_freq" || *on_b => match freq(arg(0)) {
            // Both the same without a split: nothing to do.
            Some(f) if !s.split && f == s.rx_hz => set(None),
            Some(f) => {
                s.tx_hz = f;
                s.split = true;
                set(Some(RigCommand::Tx(f)))
            }
            None => Err(INVALID),
        },
        "set_freq" => match freq(arg(0)) {
            Some(f) => {
                s.rx_hz = f;
                if !s.split {
                    s.tx_hz = f;
                }
                set(Some(RigCommand::Rx(f)))
            }
            None => Err(INVALID),
        },
        "set_mode" | "set_split_mode" => {
            let width = arg(1).parse::<f64>().ok().filter(|w| *w > 0.0);
            let mode = match arg(0) {
                "USB" => "USB",
                "PKTUSB" => "PKTUSB",
                "CW" => "CW",
                _ => "",
            };
            // One mode for both ways.
            if mode.is_empty() || (name == "set_split_mode" && mode != s.mode) {
                Err(INVALID)
            } else {
                s.mode = mode;
                set(Some(RigCommand::Mode(mode, width)))
            }
        }
        "set_split_vfo" => match arg(0) {
            "0" | "1" => {
                s.split = arg(0) == "1";
                if !s.split {
                    s.tx_hz = s.rx_hz;
                }
                set(Some(RigCommand::Split(s.split)))
            }
            _ => Err(INVALID),
        },
        "set_vfo" => match arg(0) {
            "VFOA" | "Main" | "MainA" | "RX" => {
                *on_b = false;
                set(None)
            }
            "VFOB" | "Sub" | "SubA" | "TX" => {
                *on_b = true;
                set(None)
            }
            "VFO" | "currVFO" => set(None),
            _ => Err(INVALID),
        },
        "set_ptt" => match arg(0) {
            "0" => {
                s.ptt = false;
                set(Some(RigCommand::Ptt(false)))
            }
            "1" | "2" | "3" if s.can_key => {
                s.ptt = true;
                set(Some(RigCommand::Ptt(true)))
            }
            "1" | "2" | "3" => Err(REJECTED),
            _ => Err(INVALID),
        },
        _ => Err(NOT_AVAILABLE),
    };
    let (fields, command, code) = match result {
        Ok((f, c)) => (f, c, 0),
        Err(e) => (Vec::new(), None, e),
    };
    let mut out = String::new();
    if extended {
        out += &format!("{name}: {}\n", args.join(" "));
        for (n, v) in &fields {
            out += &format!("{n}: {v}\n");
        }
        out += &format!("RPRT {code}\n");
    } else if fields.is_empty() {
        out += &format!("RPRT {code}\n");
    } else {
        for (_, v) in &fields {
            out += &format!("{v}\n");
        }
    }
    (Some(out), command)
}

/// What Hamlib asks for when it connects (protocol version 0): modes USB, CW and PKTUSB
/// (0x806) on the transponder, received and sent, in 10 Hz steps.
const DUMP_STATE: &str = "0
2
1
10489400000.000000 10490100000.000000 0x806 -1 -1 0x3 0x0
0 0 0 0 0 0 0
10489400000.000000 10490100000.000000 0x806 1 1000 0x3 0x0
0 0 0 0 0 0 0
0x806 10
0 0
0x804 2400
0x2 500
0 0
0
0
0
0
0
0
0x0
0x0
0x40000000
0x0
0x0
0x0
";

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    fn ask(line: &str, s: &mut RigState) -> (String, Option<RigCommand>) {
        let (a, c) = handle(line, s, &mut false);
        (a.unwrap_or_default(), c)
    }

    #[test]
    fn reads_and_sets() {
        let mut s = RigState::default();
        assert_eq!(ask("f", &mut s), ("10489725000\n".into(), None));
        assert_eq!(ask("F 10489540000.000000", &mut s), ("RPRT 0\n".into(), Some(RigCommand::Rx(10_489.540e6))));
        // Read back at once, before the window has taken it.
        assert_eq!(ask("\\get_freq", &mut s).0, "10489540000\n");
        assert_eq!(ask("i", &mut s).0, "10489540000\n");
        assert_eq!(ask("F 14074000", &mut s), ("RPRT -1\n".into(), None));
        assert_eq!(ask("F NaN", &mut s), ("RPRT -1\n".into(), None));
        assert_eq!(ask("m", &mut s).0, "USB\n2400\n");
        assert_eq!(ask("M PKTUSB -1", &mut s).1, Some(RigCommand::Mode("PKTUSB", None)));
        assert_eq!(ask("M CW 500", &mut s).1, Some(RigCommand::Mode("CW", Some(500.0))));
        assert_eq!(ask("M LSB 2400", &mut s), ("RPRT -1\n".into(), None));
        assert_eq!(ask("S 1 VFOB", &mut s).1, Some(RigCommand::Split(true)));
        assert_eq!(ask("s", &mut s).0, "1\nVFOB\n");
        assert_eq!(ask("I 10489541000", &mut s).1, Some(RigCommand::Tx(10_489.541e6)));
        assert_eq!(ask("f", &mut s).0, "10489540000\n");
        assert_eq!(ask("+f", &mut s).0, "get_freq: \nFrequency: 10489540000\nRPRT 0\n");
        assert_eq!(ask("W anything", &mut s).0, "RPRT -11\n");
        assert_eq!(ask("ğ", &mut s).0, "RPRT -11\n");
        assert_eq!(ask("+", &mut s).0, "RPRT -11\n");
        assert_eq!(handle("q", &mut s, &mut false), (None, None));
        // As Hamlib sets a split: over to VFO B, its frequency, and back.
        let (mut s, mut b) = (RigState::default(), false);
        let mut go = |line: &str| handle(line, &mut s, &mut b);
        go("S 1 VFOB");
        go("V VFOB");
        assert_eq!(go("F 10489730000").1, Some(RigCommand::Tx(10_489.730e6)));
        assert_eq!(go("f").0.as_deref(), Some("10489730000\n"));
        go("V VFOA");
        assert_eq!(go("f").0.as_deref(), Some("10489725000\n"));
    }

    #[test]
    fn keys_only_when_allowed() {
        let mut s = RigState::default();
        assert_eq!(ask("T 1", &mut s), ("RPRT -9\n".into(), None));
        assert_eq!(ask("t", &mut s).0, "0\n");
        s.can_key = true;
        assert_eq!(ask("T 1", &mut s), ("RPRT 0\n".into(), Some(RigCommand::Ptt(true))));
        assert_eq!(ask("t", &mut s).0, "1\n");
        assert_eq!(ask("T 0", &mut s).1, Some(RigCommand::Ptt(false)));
    }

    #[test]
    fn over_the_network() {
        let r = Rigctl::start(0, || {}).unwrap();
        let connect = || {
            let c = TcpStream::connect((Ipv4Addr::LOCALHOST, r.port)).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            (BufReader::new(c.try_clone().unwrap()), c)
        };
        let wait = |f: &dyn Fn() -> bool| (0..200).any(|_| f() || { thread::sleep(Duration::from_millis(10)); false });
        r.publish(RigState { can_key: true, ..Default::default() });
        let (mut rx, mut tx) = connect();
        let mut line = String::new();
        tx.write_all(b"T 1\nf\n").unwrap();
        rx.read_line(&mut line).unwrap();
        rx.read_line(&mut line).unwrap();
        assert_eq!(line, "RPRT 0\n10489725000\n");
        assert_eq!(r.take(), vec![RigCommand::Ptt(true)]);
        // The program gone: the transmitter is let go.
        drop((rx, tx));
        let released = Mutex::new(Vec::new());
        assert!(wait(&|| {
            released.lock().unwrap().extend(r.take());
            *released.lock().unwrap() == vec![RigCommand::Ptt(false)]
        }));
        assert!(wait(&|| r.clients() == 0));
        // A browser is turned away before its body is read.
        let (mut rx, mut tx) = connect();
        tx.write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\n\r\nT 1\n").unwrap();
        let mut all = Vec::new();
        let _ = rx.read_to_end(&mut all);
        assert!(all.is_empty() && r.take().is_empty());
    }
}
