//! WSJT-X's UDP messages, for programs that follow it on this computer (GridTracker,
//! JTAlert, loggers): the decodes, the state and the contacts logged go out; a station
//! picked there and "halt Tx" come in.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use crate::adif::Record;
use crate::ft8::worker::Ft8Message;

pub const PORT: u16 = 2237;
const MAGIC: u32 = 0xadbc_cbda;
const SCHEMA: u32 = 3;
/// The name the other programs see.
pub const ID: &str = "QO-ALL";
const HEARTBEAT: Duration = Duration::from_secs(15);

/// A message put together as Qt's QDataStream writes it.
struct Packet(Vec<u8>);

impl Packet {
    fn new(kind: u32) -> Self {
        let mut p = Self(Vec::new());
        p.u32(MAGIC).u32(SCHEMA).u32(kind).text(ID);
        p
    }
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn flag(&mut self, v: bool) -> &mut Self {
        self.u8(v as u8)
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend(v.to_be_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend(v.to_be_bytes());
        self
    }
    fn f64(&mut self, v: f64) -> &mut Self {
        self.0.extend(v.to_be_bytes());
        self
    }
    fn text(&mut self, v: &str) -> &mut Self {
        self.u32(v.len() as u32);
        self.0.extend(v.as_bytes());
        self
    }
    /// "20261109" and "140512" as a QDateTime in UTC.
    fn date_time(&mut self, date: &str, time: &str) -> &mut Self {
        let n = |t: &str, r: std::ops::Range<usize>| t.get(r).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
        let (y, m, d) = (n(date, 0..4), n(date, 4..6).max(1), n(date, 6..8).max(1));
        // Civil date to the Julian day.
        let a = (14 - m) / 12;
        let (y, m) = (y + 4_800 - a, m + 12 * a - 3);
        let julian = d + (153 * m + 2) / 5 + 365 * y + y / 4 - y / 100 + y / 400 - 32_045;
        let ms = (n(time, 0..2) * 3_600 + n(time, 2..4) * 60 + n(time, 4..6)) * 1_000;
        self.u64(julian as u64).u32(ms as u32).u8(1)
    }
}

/// Takes a message apart; None at the first thing missing.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn bytes<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.0.split_at_checked(N)?;
        self.0 = rest;
        head.try_into().ok()
    }
    fn u32(&mut self) -> Option<u32> {
        self.bytes().map(u32::from_be_bytes)
    }
    fn text(&mut self) -> Option<String> {
        let len = self.u32()?;
        // Qt's null string.
        if len == u32::MAX {
            return Some(String::new());
        }
        let (head, rest) = self.0.split_at_checked(len as usize)?;
        self.0 = rest;
        Some(String::from_utf8_lossy(head).into_owned())
    }
}

/// What another program asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// Answer the station of this decode: "FT8" or "FT4", its text and audio place (Hz).
    Reply { mode: &'static str, text: String, audio_hz: u32 },
    HaltTx,
}

fn request(data: &[u8]) -> Option<Request> {
    let mut r = Reader(data);
    if r.u32()? != MAGIC {
        return None;
    }
    let _schema = r.u32()?;
    let kind = r.u32()?;
    if r.text()? != ID {
        return None;
    }
    match kind {
        4 => {
            let (_time, _snr, _dt) = (r.u32()?, r.u32()?, r.bytes::<8>()?);
            let audio_hz = r.u32()?;
            let mode = match r.text()?.as_str() {
                "~" => "FT8",
                "+" => "FT4",
                _ => return None,
            };
            Some(Request::Reply { mode, text: r.text()?, audio_hz })
        }
        8 => Some(Request::HaltTx),
        _ => None,
    }
}

/// The station's state as WSJT-X tells it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub dial_hz: f64,
    pub mode: &'static str,
    pub dx_call: String,
    pub dx_grid: String,
    pub report: String,
    pub tx_enabled: bool,
    pub transmitting: bool,
    pub tx_audio_hz: u32,
    pub my_call: String,
    pub my_grid: String,
    pub slot_s: u32,
    pub tx_message: String,
}

pub struct Link {
    socket: UdpSocket,
    to: SocketAddr,
    pub port: u16,
    heartbeat: Option<Instant>,
    last: Option<(Status, Instant)>,
}

impl Link {
    pub fn open(port: u16) -> Result<Self, String> {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).and_then(|s| s.set_nonblocking(true).map(|_| s)).map_err(|e| format!("UDP {port}: {e}"))?;
        Ok(Self { socket, to: (Ipv4Addr::LOCALHOST, port).into(), port, heartbeat: None, last: None })
    }

    /// Nobody listening is no error.
    fn send(&self, p: &Packet) {
        let _ = self.socket.send_to(&p.0, self.to);
    }

    /// Called often: the heartbeat, and the state when it changed (or every few seconds).
    pub fn status(&mut self, s: Status) {
        let now = Instant::now();
        if self.heartbeat.is_none_or(|t| now - t >= HEARTBEAT) {
            self.heartbeat = Some(now);
            let mut p = Packet::new(0);
            p.u32(SCHEMA).text(env!("CARGO_PKG_VERSION")).text("");
            self.send(&p);
        }
        if self.last.as_ref().is_some_and(|(l, t)| *l == s && now - *t < Duration::from_secs(5)) {
            return;
        }
        let mut p = Packet::new(1);
        p.u64(s.dial_hz.round() as u64).text(s.mode).text(&s.dx_call).text(&s.report).text(s.mode);
        p.flag(s.tx_enabled).flag(s.transmitting).flag(false).u32(s.tx_audio_hz).u32(s.tx_audio_hz);
        p.text(&s.my_call).text(&s.my_grid).text(&s.dx_grid).flag(false).text("").flag(false).u8(0);
        p.u32(u32::MAX).u32(s.slot_s).text("Default").text(&s.tx_message);
        self.send(&p);
        self.last = Some((s, now));
    }

    pub fn decode(&self, m: &Ft8Message) {
        let mut p = Packet::new(2);
        p.flag(true).u32((m.slot % 86_400) as u32 * 1_000).u32(m.snr_db.round() as i32 as u32).f64(m.dt_s as f64);
        p.u32(m.audio_hz.round() as u32).text(if m.mode == "FT4" { "+" } else { "~" }).text(&m.text).flag(false).flag(false);
        self.send(&p);
    }

    /// A contact as it went into the log.
    pub fn logged(&self, r: &Record) {
        let g = |n: &str| r.get(n).unwrap_or_default();
        let hz = (g("FREQ").parse::<f64>().unwrap_or(0.0) * 1e6).round() as u64;
        let mut p = Packet::new(5);
        p.date_time(g("QSO_DATE_OFF"), g("TIME_OFF")).text(g("CALL")).text(g("GRIDSQUARE")).u64(hz).text(&r.mode());
        p.text(g("RST_SENT")).text(g("RST_RCVD")).text("").text("").text(g("NAME")).date_time(g("QSO_DATE"), g("TIME_ON"));
        p.text("").text(g("STATION_CALLSIGN")).text(g("MY_GRIDSQUARE")).text("").text("").text(g("PROP_MODE"));
        self.send(&p);
        let mut p = Packet::new(12);
        p.text(&format!("\n<adif_ver:5>3.1.0\n<programid:6>QO-ALL\n<EOH>\n{}", r.text()));
        self.send(&p);
    }

    pub fn requests(&self) -> Vec<Request> {
        let mut out = Vec::new();
        let mut buf = [0u8; 2_048];
        // On Windows a closed port at the other end shows up as an error here: read on.
        for _ in 0..64 {
            match self.socket.recv_from(&mut buf) {
                Ok((n, _)) => out.extend(request(&buf[..n])),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => {}
            }
        }
        out
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.send(&Packet::new(6));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(id: &str, mode: &str) -> Vec<u8> {
        let mut p = Packet(Vec::new());
        p.u32(MAGIC).u32(2).u32(4).text(id).u32(45_000).u32((-7i32) as u32).f64(0.1).u32(870).text(mode).text("CQ EA7HJ IM76").flag(false).u8(0);
        p.0
    }

    #[test]
    fn replies_are_read() {
        assert_eq!(request(&reply(ID, "~")), Some(Request::Reply { mode: "FT8", text: "CQ EA7HJ IM76".into(), audio_hz: 870 }));
        assert_eq!(request(&reply("WSJT-X", "~")), None, "meant for another program");
        assert_eq!(request(&reply(ID, "&")), None);
        assert_eq!(request(&Packet::new(8).0), Some(Request::HaltTx));
        let whole = reply(ID, "+");
        for n in 0..whole.len() - 2 {
            assert_eq!(request(&whole[..n]), None, "cut after {n}");
        }
    }

    #[test]
    fn dates_as_qt_writes_them() {
        let mut p = Packet(Vec::new());
        p.date_time("20000101", "120001");
        assert_eq!(p.0[..8], 2_451_545u64.to_be_bytes());
        assert_eq!(p.0[8..12], 43_201_000u32.to_be_bytes());
        assert_eq!(p.0[12], 1);
    }

    #[test]
    fn goes_out_and_comes_in() {
        let other = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        other.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut link = Link::open(other.local_addr().unwrap().port()).unwrap();
        let mut buf = [0u8; 2_048];
        let mut next = || {
            let (n, from) = other.recv_from(&mut buf).unwrap();
            let mut r = Reader(&buf[..n]);
            assert_eq!((r.u32(), r.u32()), (Some(MAGIC), Some(SCHEMA)));
            let kind = r.u32().unwrap();
            assert_eq!(r.text().as_deref(), Some(ID));
            (kind, r.0.to_vec(), from)
        };
        let s = Status { dial_hz: 10_489.540e6, mode: "FT8", ..Default::default() };
        link.status(s.clone());
        link.status(s);
        assert_eq!(next().0, 0);
        let (kind, body, from) = next();
        assert_eq!((kind, &body[..8]), (1, &10_489_540_000u64.to_be_bytes()[..]));
        link.decode(&Ft8Message { mode: "FT8", slot: 1_794_075_030, snr_db: -7.2, dt_s: 0.1, audio_hz: 870.0, text: "CQ EA7HJ IM76".into() });
        let (kind, body, _) = next();
        assert_eq!(kind, 2);
        let mut r = Reader(&body);
        assert_eq!((r.bytes::<1>(), r.u32(), r.u32().map(|v| v as i32)), (Some([1]), Some(65_430_000), Some(-7)));
        let mut record = Record::default();
        for (k, v) in [("CALL", "DL1ABC"), ("MODE", "SSB"), ("QSO_DATE", "20261112"), ("TIME_ON", "1405")] {
            record.set(k, v);
        }
        link.logged(&record);
        assert_eq!(next().0, 5);
        let (kind, body, _) = next();
        assert!(kind == 12 && String::from_utf8_lossy(&body).contains("<CALL:6>DL1ABC"));
        // What comes back goes to the port it was sent from.
        other.send_to(&reply(ID, "~"), from).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(link.requests().len(), 1);
        drop(link);
        assert_eq!(next().0, 6);
    }
}
