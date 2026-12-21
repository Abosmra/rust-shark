//! Background thread that owns the USB handles.
//!
//! - Status channel (usage page 0x0A): read continuously for battery, acks and
//!   DPI-level changes made on the mouse itself.
//! - Feature channel (usage page 0x0B): settings are written with
//!   HidD_SetFeature at their exact length, like the official driver does.

use crate::protocol::{self, StatusMsg};
use std::ffi::CStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use windows_sys::Win32::Devices::HumanInterfaceDevice::HidD_SetFeature;
use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};

#[derive(Clone, Default)]
pub struct Status {
    pub connected: bool,
    pub wired: bool,
    /// (state, level 1..=10)
    pub battery: Option<(u8, u8)>,
    /// DPI level the mouse switched to on its own; taken by the UI.
    pub dpi_event: Option<u8>,
    pub pending_jobs: usize,
    pub last_write_failed: bool,
    /// A write failed; the mouse may be out of sync until the profile is re-sent.
    pub resync_needed: bool,
    /// Number of write acknowledgements received from the receiver.
    pub acks: u32,
    /// The last write got no reply (mouse asleep?); resend once it reports battery again.
    pub awaiting_wake: bool,
    /// Jobs in a row that got no reply; resends stop after a few (e.g. a mode that never replies).
    pub no_reply_streak: u32,
}

pub enum Step {
    Packet(Vec<u8>),
    Macro(Vec<Vec<u8>>),
    Pause(u64),
    /// Flush queued steps, close USB handles, and terminate the worker thread.
    Shutdown,
}

/// Build the full sequence of packets to write a complete profile to the mouse.
pub fn full_profile_steps(p: &protocol::Profile) -> Vec<Step> {
    let mut steps = vec![
        Step::Packet(protocol::pkt_begin()),
        Step::Pause(500),
        Step::Packet(protocol::pkt_dpi(p)),
        Step::Packet(protocol::pkt_light_power(p)),
        Step::Packet(protocol::pkt_polling(p)),
        Step::Packet(protocol::pkt_buttons(p)),
    ];
    for (_, chunks) in protocol::all_macro_uploads(p) {
        steps.push(Step::Macro(chunks));
    }
    steps
}

fn lock_status(st: &Mutex<Status>) -> MutexGuard<'_, Status> {
    st.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone)]
pub struct Device {
    tx: mpsc::Sender<Vec<Step>>,
    pub status: Arc<Mutex<Status>>,
    finished: Arc<AtomicBool>,
    /// The app is quitting: don't spend retries on a mouse that isn't answering.
    closing: Arc<AtomicBool>,
}

/// Longest wait for queued writes when quitting. A full profile takes about 1.5 s, plus
/// up to 3 s per macro.
pub const SHUTDOWN_WAIT: Duration = Duration::from_secs(6);

impl Device {
    pub fn start(ctx: egui::Context) -> Self {
        let (tx, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(Status::default()));
        let finished = Arc::new(AtomicBool::new(false));
        let closing = Arc::new(AtomicBool::new(false));
        // Test hook: SHARK_OFFLINE never touches USB; SHARK_FAKE_BATTERY="state,level"
        // pretends a mouse is connected with that battery report.
        if std::env::var_os("SHARK_OFFLINE").is_some() {
            if let Some((a, b)) = std::env::var("SHARK_FAKE_BATTERY").ok().and_then(|v| {
                let (a, b) = v.split_once(',')?;
                Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
            }) {
                let mut s = lock_status(&status);
                s.connected = true;
                s.battery = Some((a, b));
            }
            finished.store(true, Ordering::SeqCst);
            return Device { tx, status, finished, closing };
        }
        let st = status.clone();
        let fin = finished.clone();
        let cls = closing.clone();
        std::thread::Builder::new()
            .name("shark-usb".into())
            .spawn(move || worker(rx, st, ctx, fin, cls))
            .expect("spawn usb thread");
        Device { tx, status, finished, closing }
    }

    /// A device whose jobs the test receives itself.
    #[cfg(test)]
    pub fn fake() -> (Self, mpsc::Receiver<Vec<Step>>) {
        let (tx, rx) = mpsc::channel();
        (Device { tx, status: Arc::default(), finished: Arc::new(AtomicBool::new(true)), closing: Arc::default() }, rx)
    }

    pub fn send(&self, steps: Vec<Step>) {
        if steps.is_empty() {
            return;
        }
        let mut s = lock_status(&self.status);
        if self.tx.send(steps).is_ok() {
            s.pending_jobs += 1;
        }
    }

    pub fn snapshot(&self) -> Status {
        lock_status(&self.status).clone()
    }

    /// True once after a failed write, when the receiver is connected again.
    pub fn take_resync(&self) -> bool {
        let mut s = lock_status(&self.status);
        let r = s.resync_needed && s.connected && s.pending_jobs == 0 && !s.awaiting_wake && s.no_reply_streak <= 2;
        if r {
            s.resync_needed = false;
        }
        r
    }

    pub fn take_dpi_event(&self) -> Option<u8> {
        lock_status(&self.status).dpi_event.take()
    }

    /// Ask the worker thread to finish queued writes, close USB handles, and exit.
    /// False if they were still running when the wait ran out.
    pub fn shutdown(&self) -> bool {
        self.closing.store(true, Ordering::SeqCst);
        let _ = self.tx.send(vec![Step::Shutdown]);
        let start = Instant::now();
        while !self.finished.load(Ordering::SeqCst) && start.elapsed() < SHUTDOWN_WAIT {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.finished.load(Ordering::SeqCst)
    }
}

struct Feature(HANDLE);
unsafe impl Send for Feature {}

impl Feature {
    fn open(path: &CStr) -> Option<Self> {
        let wide: Vec<u16> = path.to_string_lossy().encode_utf16().chain(Some(0)).collect();
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE || h.is_null() {
            None
        } else {
            Some(Feature(h))
        }
    }

    fn set(&self, data: &[u8]) -> bool {
        // Report 0x10 reboots the mouse into its bootloader (firmware-update mode).
        if data.first() == Some(&0x10) {
            return false;
        }
        unsafe { HidD_SetFeature(self.0, data.as_ptr() as _, data.len() as u32) != 0 }
    }
}

impl Drop for Feature {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

struct Conn {
    status_dev: hidapi::HidDevice,
    feature: Feature,
    wired: bool,
    /// Last write result seen: (accepted, report id).
    ack: Option<(bool, u8)>,
    closing: Arc<AtomicBool>,
}

/// How a settings write ended.
#[derive(Debug, PartialEq)]
enum Sent {
    Confirmed,
    /// Written, but the mouse never accepted it (asleep, out of range, or it kept rejecting it).
    NoReply,
    /// The USB write itself failed: the receiver is gone.
    Lost,
}

fn connect(api: &mut hidapi::HidApi, closing: &Arc<AtomicBool>) -> Option<Conn> {
    let _ = api.refresh_devices();
    for pid in protocol::PIDS {
        let devs: Vec<_> = api
            .device_list()
            .filter(|d| d.vendor_id() == protocol::VID && d.product_id() == pid)
            .collect();
        let status = devs.iter().find(|d| d.usage_page() == protocol::STATUS_PAGE);
        let feat = devs.iter().find(|d| d.usage_page() == protocol::FEATURE_PAGE);
        if let (Some(s), Some(f)) = (status, feat) {
            let status_dev = match api.open_path(s.path()) {
                Ok(d) => d,
                Err(_) => continue,
            };
            if let Some(feature) = Feature::open(f.path()) {
                return Some(Conn { status_dev, feature, wired: pid == 0xFA61, ack: None, closing: closing.clone() });
            }
        }
    }
    None
}

impl Conn {
    /// Read status reports for up to `ms`. Returns false if the device is gone.
    fn pump(&mut self, ms: u64, st: &Mutex<Status>, ctx: &egui::Context) -> bool {
        let end = Instant::now() + Duration::from_millis(ms);
        let mut buf = [0u8; 64];
        loop {
            let left = end.saturating_duration_since(Instant::now()).as_millis() as i32;
            match self.status_dev.read_timeout(&mut buf, left.clamp(1, 50)) {
                Ok(n) if n > 0 => {
                    if let Some(msg) = protocol::parse_status(&buf[..n]) {
                        let mut s = lock_status(st);
                        match msg {
                            StatusMsg::Battery { state, level } => {
                                // battery reports only flow while the mouse is awake
                                s.awaiting_wake = false;
                                if s.battery != Some((state, level)) {
                                    s.battery = Some((state, level));
                                    crate::tray::wake(ctx);
                                }
                            }
                            StatusMsg::Ack { ok, report } => {
                                self.ack = Some((ok, report));
                                if ok {
                                    s.acks += 1;
                                }
                            }
                            StatusMsg::DpiLevel(l) => {
                                s.dpi_event = Some(l);
                                crate::tray::wake(ctx);
                            }
                            StatusMsg::Other(_) => {}
                        }
                    }
                }
                Ok(_) => {}
                Err(_) => return false,
            }
            if Instant::now() >= end {
                return true;
            }
        }
    }

    /// Write one packet and wait for the mouse's 0x50 reply for that report
    /// (~0.2 s on the X6). Rejected or unanswered writes are retried, 3 tries in all,
    /// like the official app.
    fn send_acked(&mut self, data: &[u8], st: &Mutex<Status>, ctx: &egui::Context) -> Sent {
        for _ in 0..3 {
            match self.write_wait(data, 1000, st, ctx) {
                Some(Some(true)) => return Sent::Confirmed,
                Some(None) if self.closing.load(Ordering::SeqCst) => return Sent::NoReply,
                Some(_) => {} // rejected or no reply: try again
                None => return Sent::Lost,
            }
        }
        Sent::NoReply
    }

    /// One write, then wait up to `ms` for its reply. None = USB failure;
    /// Some(None) = no reply; Some(Some(ok)) = accepted / rejected.
    fn write_wait(&mut self, data: &[u8], ms: u64, st: &Mutex<Status>, ctx: &egui::Context) -> Option<Option<bool>> {
        let &report_id = data.first()?;
        self.ack = None;
        if !self.feature.set(data) {
            return None;
        }
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(ms) {
            if !self.pump(25, st, ctx) {
                return None;
            }
            if let Some((ok, report)) = self.ack {
                if report == report_id {
                    return Some(Some(ok));
                }
            }
        }
        Some(None)
    }

    fn send_macro(&mut self, chunks: &[Vec<u8>], st: &Mutex<Status>, ctx: &egui::Context) -> Sent {
        // Up to a second per chunk, like the official app; a reply ends the wait early.
        upload_macro(chunks, |c| self.write_wait(c, 1000, st, ctx))
    }
}

/// Send a macro's chunks with `write` (see `Conn::write_wait`), up to 3 times if the mouse
/// rejects it. Only the reply to the last chunk counts, as that one completes the checksum.
/// shortcut: replies to chunks aren't confirmed on the X6 yet, so silence isn't treated as
/// a failure here; make it one if chunks turn out to be acked.
fn upload_macro(chunks: &[Vec<u8>], mut write: impl FnMut(&[u8]) -> Option<Option<bool>>) -> Sent {
    for _ in 0..3 {
        let mut reply = None;
        for c in chunks {
            match write(c) {
                Some(r) => reply = r,
                None => return Sent::Lost,
            }
        }
        if reply != Some(false) {
            return Sent::Confirmed;
        }
    }
    Sent::NoReply
}

struct FinishGuard(Arc<AtomicBool>);
impl Drop for FinishGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn worker(rx: mpsc::Receiver<Vec<Step>>, st: Arc<Mutex<Status>>, ctx: egui::Context, finished: Arc<AtomicBool>, closing: Arc<AtomicBool>) {
    let _guard = FinishGuard(finished);
    let mut api = match hidapi::HidApi::new() {
        Ok(a) => a,
        Err(_) => return,
    };
    let mut conn: Option<Conn> = None;
    let mut last_try: Option<Instant> = None;

    loop {
        if conn.is_none() && last_try.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
            last_try = Some(Instant::now());
            conn = connect(&mut api, &closing);
            let mut s = lock_status(&st);
            s.connected = conn.is_some();
            s.wired = conn.as_ref().map(|c| c.wired).unwrap_or(false);
            if conn.is_none() {
                s.battery = None;
            }
            crate::tray::wake(&ctx);
        }

        match rx.try_recv() {
            Ok(steps) => {
                let mut result = Sent::Confirmed;
                let mut shutdown = false;
                if let Some(c) = conn.as_mut() {
                    for step in steps {
                        let r = match &step {
                            Step::Packet(p) => c.send_acked(p, &st, &ctx),
                            Step::Macro(chunks) => c.send_macro(chunks, &st, &ctx),
                            Step::Pause(ms) => if c.pump(*ms, &st, &ctx) { Sent::Confirmed } else { Sent::Lost },
                            Step::Shutdown => {
                                shutdown = true;
                                break;
                            }
                        };
                        if r == Sent::Lost {
                            result = Sent::Lost;
                            break;
                        }
                        if r == Sent::NoReply {
                            result = Sent::NoReply; // keep going: the rest may still land
                            if closing.load(Ordering::SeqCst) {
                                break;
                            }
                        }
                    }
                } else {
                    shutdown = steps.iter().any(|s| matches!(s, Step::Shutdown));
                    if !shutdown {
                        result = Sent::Lost;
                    }
                }
                if shutdown {
                    let mut s = lock_status(&st);
                    s.pending_jobs = s.pending_jobs.saturating_sub(1);
                    return;
                }
                let lost = result == Sent::Lost;
                if lost {
                    conn = None;
                }
                let mut s = lock_status(&st);
                s.pending_jobs = s.pending_jobs.saturating_sub(1);
                s.last_write_failed = result != Sent::Confirmed;
                s.resync_needed |= result != Sent::Confirmed;
                // no reply: wait for the mouse to wake (battery report) before resending
                s.awaiting_wake = result == Sent::NoReply;
                s.no_reply_streak = if result == Sent::NoReply { s.no_reply_streak + 1 } else { 0 };
                if lost {
                    s.connected = false;
                    s.battery = None;
                }
                crate::tray::wake(&ctx);
                continue;
            }
            Err(mpsc::TryRecvError::Disconnected) => return,
            Err(mpsc::TryRecvError::Empty) => {}
        }

        match conn.as_mut() {
            Some(c) => {
                if !c.pump(100, &st, &ctx) {
                    conn = None;
                    let mut s = lock_status(&st);
                    s.connected = false;
                    s.battery = None;
                    crate::tray::wake(&ctx);
                }
            }
            None => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_macro_is_retried_then_reported() {
        let chunks = vec![vec![0u8]; 3];
        // replies to each write in turn, then the result and how many writes it took
        let run = |replies: &[Option<Option<bool>>]| {
            let mut n = 0;
            let r = upload_macro(&chunks, |_| {
                n += 1;
                replies[(n - 1) % replies.len()]
            });
            (r, n)
        };
        let (ok, no, quiet) = (Some(Some(true)), Some(Some(false)), Some(None));
        assert_eq!(run(&[ok]), (Sent::Confirmed, 3));
        assert_eq!(run(&[quiet]), (Sent::Confirmed, 3));
        assert_eq!(run(&[no, no, ok]), (Sent::Confirmed, 3)); // only the last reply counts
        assert_eq!(run(&[ok, ok, no, ok, ok, ok]), (Sent::Confirmed, 6));
        assert_eq!(run(&[no]), (Sent::NoReply, 9));
        assert_eq!(run(&[ok, None]), (Sent::Lost, 2));
    }

    #[test]
    fn send_on_closed_channel_does_not_leak_pending_jobs() {
        let (tx, rx) = mpsc::channel();
        drop(rx);
        let dev = Device {
            tx,
            status: Arc::new(Mutex::new(Status::default())),
            finished: Arc::new(AtomicBool::new(true)),
            closing: Arc::default(),
        };
        dev.send(vec![Step::Pause(1)]);
        assert_eq!(dev.snapshot().pending_jobs, 0);
    }
}
