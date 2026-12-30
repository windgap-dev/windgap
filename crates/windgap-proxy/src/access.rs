//! The access log: one line per request, written by a thread of its own.
//!
//! A request writes its line into a buffer that the writer empties, and
//! nothing else: no allocation, and no wait for the output. While requests
//! come, the writer looks into the buffer every few milliseconds by itself,
//! so a request does not have to wake it either. When the buffer is full the
//! line is dropped and counted, so a slow log never slows a request.

use std::cell::RefCell;
use std::fmt::Display;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http::Method;

/// Bytes of lines that may wait for the writer.
const WAITING: usize = 4 * 1024 * 1024;
/// How long the writer lets lines gather after a write, before it looks
/// again.
const GATHER: Duration = Duration::from_millis(5);
/// The least time between two reports of dropped lines.
const REPORT_EVERY: Duration = Duration::from_secs(1);

/// What one request leaves in the log.
pub struct Entry<'a> {
    pub at: SystemTime,
    pub method: &'a Method,
    pub path: &'a str,
    /// 0 when no response was written.
    pub status: u16,
    /// The name of the route, empty when none matched.
    pub route: &'a str,
    pub upstream: Option<SocketAddr>,
    /// Tries at a backend.
    pub tries: usize,
    pub error: Option<&'a dyn Display>,
}

/// The lines that wait for the writer.
#[derive(Default)]
struct Waiting {
    lines: Vec<u8>,
    /// All bytes ever put in `lines`.
    recorded: u64,
    /// The writer found nothing and sleeps until it is woken.
    parked: bool,
    /// No more lines come.
    closed: bool,
}

#[derive(Default)]
struct Shared {
    waiting: Mutex<Waiting>,
    /// Wakes the writer.
    more: Condvar,
    /// How much of `recorded` is written.
    written: Mutex<u64>,
    /// Wakes who waits for `written`.
    progress: Condvar,
    dropped: AtomicU64,
}

pub struct AccessLog {
    /// `None` when the log is off.
    shared: Option<Arc<Shared>>,
}

thread_local! {
    /// Where a thread makes its lines, so that the buffer all threads share
    /// is held only for a copy.
    static LINE: RefCell<Line> = RefCell::default();
}

#[derive(Default)]
struct Line {
    text: Vec<u8>,
    /// The second `date` is of.
    second: u64,
    /// As `2026-12-29T10:15:30`.
    date: Vec<u8>,
}

impl AccessLog {
    /// A log on standard output, or one that keeps nothing.
    pub fn stdout(enabled: bool) -> Self {
        if enabled { Self::to(std::io::stdout()) } else { Self { shared: None } }
    }

    pub fn to(out: impl Write + Send + 'static) -> Self {
        let shared = Arc::new(Shared::default());
        let lines = shared.clone();
        std::thread::Builder::new()
            .name("access-log".into())
            .spawn(move || write_lines(&lines, out))
            .expect("starting the access log thread");
        Self { shared: Some(shared) }
    }

    pub fn enabled(&self) -> bool {
        self.shared.is_some()
    }

    /// Never waits for the output.
    pub fn record(&self, entry: &Entry<'_>) {
        let Some(shared) = &self.shared else { return };
        LINE.with_borrow_mut(|line| {
            line.text.clear();
            let _ = write_entry(line, entry);
            let mut waiting = shared.waiting.lock().expect("access log lock");
            if waiting.lines.len() + line.text.len() > WAITING {
                drop(waiting);
                shared.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
            let wake = waiting.parked;
            waiting.lines.extend_from_slice(&line.text);
            waiting.recorded += line.text.len() as u64;
            drop(waiting);
            // A writer that had lines the last time looks again by itself.
            if wake {
                shared.more.notify_one();
            }
        });
    }

    /// Waits until the lines recorded so far are written, at most `limit`.
    pub fn flush(&self, limit: Duration) {
        let Some(shared) = &self.shared else { return };
        let recorded = shared.waiting.lock().expect("access log lock").recorded;
        let written = shared.written.lock().expect("access log lock");
        let _ = shared.progress.wait_timeout_while(written, limit, |written| *written < recorded);
    }
}

impl Drop for AccessLog {
    /// Ends the writer, after the lines that wait.
    fn drop(&mut self) {
        if let Some(shared) = &self.shared {
            shared.waiting.lock().expect("access log lock").closed = true;
            shared.more.notify_one();
        }
    }
}

fn write_lines(shared: &Shared, mut out: impl Write) {
    let mut batch = Vec::new();
    let mut reported = Instant::now();
    loop {
        // One write for all the lines that wait, however many there are.
        let recorded = {
            let mut waiting = shared.waiting.lock().expect("access log lock");
            while waiting.lines.is_empty() && !waiting.closed {
                waiting.parked = true;
                waiting = shared.more.wait(waiting).expect("access log lock");
            }
            waiting.parked = false;
            if waiting.lines.is_empty() {
                return;
            }
            std::mem::swap(&mut waiting.lines, &mut batch);
            waiting.recorded
        };
        let _ = out.write_all(&batch);
        batch.clear();
        if reported.elapsed() >= REPORT_EVERY {
            let count = shared.dropped.swap(0, Ordering::Relaxed);
            if count > 0 {
                let _ = writeln!(
                    out,
                    "{}  WARN access: dropped={count} the access log could not keep up",
                    Timestamp(SystemTime::now())
                );
            }
            reported = Instant::now();
        }
        let _ = out.flush();
        *shared.written.lock().expect("access log lock") = recorded;
        shared.progress.notify_all();
        std::thread::sleep(GATHER);
    }
}

/// The same shape as the lines of the other logs.
fn write_entry(line: &mut Line, entry: &Entry<'_>) -> std::io::Result<()> {
    let since = entry.at.duration_since(UNIX_EPOCH).unwrap_or_default();
    // Most lines of a thread are of the same second as the one before.
    if line.date.is_empty() || line.second != since.as_secs() {
        line.second = since.as_secs();
        line.date.clear();
        write!(line.date, "{}", Date(since.as_secs()))?;
    }
    let out = &mut line.text;
    out.extend_from_slice(&line.date);
    write!(
        out,
        ".{:06}Z  INFO access: method={} path={:?} status={} route={:?}",
        since.subsec_micros(),
        entry.method,
        entry.path,
        entry.status,
        entry.route,
    )?;
    if let Some(upstream) = entry.upstream {
        write!(out, " upstream={upstream}")?;
    }
    write!(out, " tries={}", entry.tries)?;
    if let Some(error) = entry.error {
        write!(out, " error={error}")?;
    }
    out.push(b'\n');
    Ok(())
}

/// A time as `2026-12-29T10:15:30.123456Z`.
struct Timestamp(SystemTime);

impl Display for Timestamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let since = self.0.duration_since(UNIX_EPOCH).unwrap_or_default();
        write!(f, "{}.{:06}Z", Date(since.as_secs()), since.subsec_micros())
    }
}

/// A second counted from 1970-01-01, as `2026-12-29T10:15:30`.
struct Date(u64);

impl Display for Date {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (days, seconds) = (self.0 / 86_400, self.0 % 86_400);
        let (year, month, day) = civil(days);
        write!(f, "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60)
    }
}

/// The date of a day counted from 1970-01-01.
fn civil(days: u64) -> (u64, u64, u64) {
    // Counted from 0000-03-01, in eras of 400 years.
    let z = days + 719_468;
    let (era, day_of_era) = (z / 146_097, z % 146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 { month_from_march + 3 } else { month_from_march - 9 };
    (year_of_era + era * 400 + u64::from(month <= 2), month, day)
}

/// Collects what a log writes, for tests.
#[cfg(test)]
#[derive(Clone, Default)]
pub struct Sink(Arc<std::sync::Mutex<Vec<u8>>>);

#[cfg(test)]
impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
impl Sink {
    pub fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Receiver, channel};

    use super::*;

    fn entry(path: &str) -> Entry<'_> {
        Entry {
            at: UNIX_EPOCH + Duration::from_micros(1_798_539_330_123_456),
            method: &Method::GET,
            path,
            status: 200,
            route: "",
            upstream: Some(SocketAddr::from(([10, 0, 0, 7], 8080))),
            tries: 1,
            error: None,
        }
    }

    #[test]
    fn a_line_has_the_time_and_the_fields_of_the_request() {
        let sink = Sink::default();
        let log = AccessLog::to(sink.clone());
        assert!(log.enabled());
        log.record(&entry("/a b"));
        log.record(&Entry { upstream: None, status: 502, tries: 2, error: Some(&"refused"), ..entry("/") });
        // A line of another second, and one of another thread in the first again.
        let later = UNIX_EPOCH + Duration::from_micros(1_798_539_331_000_007);
        log.record(&Entry { at: later, method: &Method::POST, route: "default/web/0", ..entry("/next") });
        std::thread::scope(|scope| scope.spawn(|| log.record(&entry("/elsewhere"))).join().unwrap());
        log.flush(Duration::from_secs(5));
        assert_eq!(
            sink.text(),
            "2026-12-29T10:15:30.123456Z  INFO access: method=GET path=\"/a b\" status=200 route=\"\" upstream=10.0.0.7:8080 tries=1\n\
             2026-12-29T10:15:30.123456Z  INFO access: method=GET path=\"/\" status=502 route=\"\" tries=2 error=refused\n\
             2026-12-29T10:15:31.000007Z  INFO access: method=POST path=\"/next\" status=200 route=\"default/web/0\" upstream=10.0.0.7:8080 tries=1\n\
             2026-12-29T10:15:30.123456Z  INFO access: method=GET path=\"/elsewhere\" status=200 route=\"\" upstream=10.0.0.7:8080 tries=1\n"
        );
    }

    #[test]
    fn lines_that_come_while_the_writer_is_awake_are_written_without_a_wake() {
        let sink = Sink::default();
        let log = AccessLog::to(sink.clone());
        let shared = log.shared.as_ref().unwrap();
        // The first line finds the writer parked and wakes it.
        log.record(&entry("/first"));
        log.flush(Duration::from_secs(5));
        // Right after its write the writer lets lines gather and is not parked.
        assert!(!shared.waiting.lock().unwrap().parked);
        log.record(&entry("/second"));
        log.flush(Duration::from_secs(5));
        assert!(sink.text().contains("path=\"/second\""));
        // With nothing more to write it parks again.
        let started = Instant::now();
        while !shared.waiting.lock().unwrap().parked && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(shared.waiting.lock().unwrap().parked);
    }

    #[test]
    fn the_writer_ends_with_the_log_after_the_lines_that_wait() {
        let sink = Sink::default();
        let log = AccessLog::to(sink.clone());
        let shared = Arc::downgrade(log.shared.as_ref().unwrap());
        log.record(&entry("/last"));
        drop(log);
        let started = Instant::now();
        while shared.strong_count() > 0 && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(shared.strong_count(), 0, "the writer still runs");
        assert!(sink.text().contains("path=\"/last\""));
    }

    #[test]
    fn dates_follow_the_calendar() {
        let date = |seconds: u64| Timestamp(UNIX_EPOCH + Duration::from_secs(seconds)).to_string();
        assert_eq!(date(0), "1970-01-01T00:00:00.000000Z");
        assert_eq!(date(951_782_399), "2000-02-28T23:59:59.000000Z");
        assert_eq!(date(951_782_400), "2000-02-29T00:00:00.000000Z");
        assert_eq!(date(951_868_800), "2000-03-01T00:00:00.000000Z");
        assert_eq!(date(4_102_444_799), "2099-12-31T23:59:59.000000Z");
    }

    /// A writer that waits until the test lets it go on.
    struct Stuck(Receiver<()>, Sink);

    impl Write for Stuck {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let _ = self.0.recv();
            self.1.write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_log_that_cannot_keep_up_drops_lines_and_never_waits() {
        let sink = Sink::default();
        let (release, gate) = channel();
        let log = AccessLog::to(Stuck(gate, sink.clone()));
        // Far more than may wait.
        let started = Instant::now();
        let long = "/".repeat(4096);
        for _ in 0..WAITING / long.len() * 3 {
            log.record(&entry(&long));
        }
        assert!(started.elapsed() < Duration::from_secs(5), "recording waited for the writer");
        let dropped = log.shared.as_ref().unwrap().dropped.load(Ordering::Relaxed);
        assert!(dropped > 0, "nothing was dropped");

        // Later, with the writer free again, the log says how many it lost.
        drop(release);
        std::thread::sleep(REPORT_EVERY + Duration::from_millis(100));
        log.record(&entry("/after"));
        log.flush(Duration::from_secs(10));
        let text = sink.text();
        assert!(text.contains("WARN access: dropped="), "no report of dropped lines");
        assert!(text.contains("path=\"/after\""));
    }

    #[test]
    fn a_log_that_is_off_keeps_nothing() {
        let log = AccessLog::stdout(false);
        assert!(!log.enabled());
        log.record(&entry("/"));
        log.flush(Duration::from_secs(1));
    }
}
