//! Drives the Antec case temperature panel (DINK USB HID 2022:0522) from
//! Linux hwmon: one 12-byte report per interval with the CPU and GPU
//! temperatures, and a blanked panel on SIGINT/SIGTERM.
//!
//! Environment overrides, all optional:
//!
//! ```text
//! ANTEC_CPU_SENSOR=/sys/class/hwmon/hwmon4/temp1_input
//! ANTEC_GPU_SENSOR=/sys/class/hwmon/hwmon2/temp2_input
//! ANTEC_INTERVAL=1.0
//! ```

mod packet;
mod panel;
mod sensors;
mod sysfs;
#[cfg(test)]
mod testutil;

use std::env::{self, VarError};
use std::error::Error;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use packet::{Reading, build_packet};
use panel::Panel;

const DEFAULT_INTERVAL: Duration = Duration::from_secs(1);
const MAX_INTERVAL: Duration = Duration::from_secs(3600);
/// Wait before looking for the panel again after it vanished or a write failed.
const RETRY_DELAY: Duration = Duration::from_secs(2);
/// Sleep granularity: a stop signal is acted on within this long.
const TICK: Duration = Duration::from_millis(100);

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("antec-display: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let config = Config::from_env()?;
    eprintln!("cpu sensor: {}", describe(config.cpu.as_deref()));
    eprintln!("gpu sensor: {}", describe(config.gpu.as_deref()));
    if config.cpu.is_none() && config.gpu.is_none() {
        return Err(format!(
            "no CPU or GPU temperature sensor found under {}",
            sensors::HWMON_ROOT
        )
        .into());
    }

    let stop = install_signal_handlers()?;
    let mut panel = Panel::new(panel::HIDRAW_ROOT, panel::DEV_ROOT);
    serve(&config, &mut panel, &stop, &mut |line| eprintln!("{line}"));
    Ok(())
}

/// Updates the panel until `stop` is set, then blanks it.
fn serve<W: Write>(
    config: &Config,
    panel: &mut Panel<W>,
    stop: &AtomicBool,
    log: &mut dyn FnMut(String),
) {
    let mut cpu_err = Latch::default();
    let mut gpu_err = Latch::default();
    let mut panel_err = Latch::default();

    // Errors inside the loop never end it: a sensor that fails blanks its
    // half of the panel, and a panel that fails is reopened. Exiting would
    // only turn a transient fault into a systemd restart loop.
    while !stop.load(Ordering::Relaxed) {
        let cpu = read_or_blank("cpu sensor", config.cpu.as_deref(), &mut cpu_err, log);
        let gpu = read_or_blank("gpu sensor", config.gpu.as_deref(), &mut gpu_err, log);

        let was_open = panel.device().is_some();
        let wait = match panel.send(&build_packet(cpu, gpu)) {
            Ok(()) => {
                panel_err.clear();
                if !was_open {
                    log(format!("opened {}", describe(panel.device())));
                }
                config.interval
            }
            Err(e) => {
                if panel_err.set(e.to_string()) {
                    log(format!(
                        "panel: {e}; retrying every {}s",
                        RETRY_DELAY.as_secs()
                    ));
                }
                RETRY_DELAY
            }
        };
        sleep_unless_stopped(stop, wait);
    }

    // Nothing else refreshes the panel, so leave it blank rather than showing
    // a reading that goes stale. If the panel had been closed after an error,
    // this looks for it once more. SIGKILL skips all of this.
    log("stopping; blanking the panel".to_owned());
    if let Err(e) = panel.send(&build_packet(None, None)) {
        log(format!("could not blank the panel: {e}"));
    }
}

struct Config {
    cpu: Option<PathBuf>,
    gpu: Option<PathBuf>,
    interval: Duration,
}

impl Config {
    fn from_env() -> Result<Self, Box<dyn Error>> {
        let interval = interval_from(env::var("ANTEC_INTERVAL"))?;
        let hwmon = Path::new(sensors::HWMON_ROOT);
        Ok(Config {
            cpu: override_path(env::var_os("ANTEC_CPU_SENSOR"))
                .or_else(|| sensors::find_cpu(hwmon)),
            gpu: override_path(env::var_os("ANTEC_GPU_SENSOR"))
                .or_else(|| sensors::find_gpu(hwmon)),
            interval,
        })
    }
}

/// A sensor path from the environment. Unset and empty both mean auto-detect.
fn override_path(value: Option<OsString>) -> Option<PathBuf> {
    value.filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// ANTEC_INTERVAL as `env::var` returns it. Unset and empty both mean the default.
fn interval_from(value: Result<String, VarError>) -> Result<Duration, String> {
    match value {
        Ok(s) if !s.trim().is_empty() => parse_interval(&s),
        Ok(_) | Err(VarError::NotPresent) => Ok(DEFAULT_INTERVAL),
        Err(VarError::NotUnicode(_)) => Err("ANTEC_INTERVAL is not valid UTF-8".to_owned()),
    }
}

fn parse_interval(s: &str) -> Result<Duration, String> {
    let bad = || {
        format!(
            "ANTEC_INTERVAL={s:?}: want seconds, more than 0 and at most {}",
            MAX_INTERVAL.as_secs()
        )
    };
    let secs: f64 = s.trim().parse().map_err(|_| bad())?;
    // Rejects negative, NaN and infinite values, which from_secs_f64 would panic on.
    let interval = Duration::try_from_secs_f64(secs).map_err(|_| bad())?;
    if interval.is_zero() || interval > MAX_INTERVAL {
        return Err(bad());
    }
    Ok(interval)
}

fn describe(path: Option<&Path>) -> String {
    path.map_or_else(|| "none".to_owned(), |p| p.display().to_string())
}

/// Reads a sensor, turning any failure into a blanked half-panel.
fn read_or_blank(
    what: &str,
    path: Option<&Path>,
    latch: &mut Latch,
    log: &mut dyn FnMut(String),
) -> Reading {
    let path = path?;
    match sensors::read_temp(path) {
        Ok(c) => {
            if latch.clear() {
                log(format!("{what}: reading again"));
            }
            Some(c)
        }
        Err(e) => {
            if latch.set(e.to_string()) {
                log(format!("{what}: {e}; blanking its half of the panel"));
            }
            None
        }
    }
}

/// The last error from something retried every tick, so that it is logged
/// when it starts or changes rather than once a second into the journal.
#[derive(Default)]
struct Latch(Option<String>);

impl Latch {
    /// Records a failure. True if it differs from the previous one.
    fn set(&mut self, msg: String) -> bool {
        if self.0.as_ref() == Some(&msg) {
            return false;
        }
        self.0 = Some(msg);
        true
    }

    /// Records a success. True if it ends a run of failures.
    fn clear(&mut self) -> bool {
        self.0.take().is_some()
    }
}

/// SIGINT, SIGTERM and SIGQUIT set the returned flag, and the loop stops
/// cleanly. A second signal exits at once, in case the blanking write hangs.
fn install_signal_handlers() -> io::Result<Arc<AtomicBool>> {
    use signal_hook::{consts::TERM_SIGNALS, flag};

    let stop = Arc::new(AtomicBool::new(false));
    for &sig in TERM_SIGNALS {
        // Order matters: actions run in registration order, so this checks
        // the flag before the handler below sets it, and only the second
        // signal finds it already set.
        flag::register_conditional_shutdown(sig, 1, Arc::clone(&stop))?;
        flag::register(sig, Arc::clone(&stop))?;
    }
    Ok(stop)
}

/// Sleeps for `total` in short slices, returning early once `stop` is set.
fn sleep_unless_stopped(stop: &AtomicBool, total: Duration) {
    let deadline = Instant::now() + total;
    while !stop.load(Ordering::Relaxed) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        thread::sleep(left.min(TICK));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use testutil::{PANEL_UEVENT, TempTree};

    #[test]
    fn interval_parsing() {
        assert_eq!(parse_interval("1.0"), Ok(Duration::from_secs(1)));
        assert_eq!(parse_interval(" 0.5\n"), Ok(Duration::from_millis(500)));
        assert_eq!(parse_interval("3600"), Ok(MAX_INTERVAL));
        for bad in ["", "0", "-1", "abc", "NaN", "inf", "1e-12", "3601", "1e30"] {
            assert!(parse_interval(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn unset_or_empty_interval_means_default() {
        assert_eq!(
            interval_from(Err(VarError::NotPresent)),
            Ok(DEFAULT_INTERVAL)
        );
        assert_eq!(interval_from(Ok(String::new())), Ok(DEFAULT_INTERVAL));
        assert_eq!(interval_from(Ok("  ".into())), Ok(DEFAULT_INTERVAL));
        assert_eq!(interval_from(Ok("2".into())), Ok(Duration::from_secs(2)));
        assert!(interval_from(Err(VarError::NotUnicode(OsString::new()))).is_err());
        assert!(interval_from(Ok("0".into())).is_err());
    }

    #[test]
    fn empty_override_means_auto_detect() {
        assert_eq!(override_path(None), None);
        assert_eq!(override_path(Some(OsString::new())), None);
        assert_eq!(
            override_path(Some("/x/temp1_input".into())),
            Some(PathBuf::from("/x/temp1_input"))
        );
    }

    #[test]
    fn latch_logs_on_change_only() {
        let mut l = Latch::default();
        assert!(!l.clear(), "no failure to recover from");
        assert!(l.set("gone".into()));
        assert!(!l.set("gone".into()), "same error again is quiet");
        assert!(l.set("denied".into()), "a different error is logged");
        assert!(l.clear());
        assert!(!l.clear());
        assert!(
            l.set("denied".into()),
            "an old error after recovery is new again"
        );
    }

    #[test]
    fn read_or_blank_logs_once_per_failure_and_once_on_recovery() {
        let t = TempTree::new();
        let p = t.path("temp1_input");
        let mut latch = Latch::default();
        let mut lines = Vec::new();
        let mut log = |line: String| lines.push(line);

        assert_eq!(read_or_blank("cpu", None, &mut latch, &mut log), None);
        for _ in 0..3 {
            assert_eq!(read_or_blank("cpu", Some(&p), &mut latch, &mut log), None);
        }
        t.write("temp1_input", "51000\n");
        for _ in 0..3 {
            assert_eq!(
                read_or_blank("cpu", Some(&p), &mut latch, &mut log),
                Some(51.0)
            );
        }

        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].starts_with("cpu: read ")
                && lines[0].ends_with("blanking its half of the panel")
        );
        assert_eq!(lines[1], "cpu: reading again");
    }

    #[test]
    fn sleep_returns_promptly_once_stopped() {
        let stop = AtomicBool::new(true);
        let start = Instant::now();
        sleep_unless_stopped(&stop, Duration::from_secs(10));
        assert!(start.elapsed() < Duration::from_millis(50));

        let stop = AtomicBool::new(false);
        let start = Instant::now();
        sleep_unless_stopped(&stop, Duration::from_millis(250));
        assert!(start.elapsed() >= Duration::from_millis(250));
    }

    #[test]
    fn stop_during_a_long_sleep_ends_it_early() {
        let stop = AtomicBool::new(false);
        let start = Instant::now();
        thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(Duration::from_millis(50));
                stop.store(true, Ordering::Relaxed);
            });
            sleep_unless_stopped(&stop, Duration::from_secs(10));
        });
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn signal_sets_the_stop_flag_without_exiting() {
        // With the two registrations swapped, the first signal would run
        // exit(1) here and take the whole test binary down.
        let stop = install_signal_handlers().unwrap();
        assert!(!stop.load(Ordering::SeqCst));
        signal_hook::low_level::raise(signal_hook::consts::SIGTERM).unwrap();
        assert!(stop.load(Ordering::SeqCst));
    }

    /// Runs `serve` against a fake panel node until a helper thread sets the
    /// stop flag, and returns what was written to the node and the log.
    fn serve_for(t: &TempTree, config: &Config, run_for: Duration) -> (Vec<u8>, Vec<String>) {
        t.hidraw("hidraw1", PANEL_UEVENT);
        t.write("dev/hidraw1", "");
        let mut panel = Panel::new(t.path("class"), t.path("dev"));
        let stop = AtomicBool::new(false);
        let mut lines = Vec::new();
        thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(run_for);
                stop.store(true, Ordering::Relaxed);
            });
            serve(config, &mut panel, &stop, &mut |line| lines.push(line));
        });
        (fs::read(t.path("dev/hidraw1")).unwrap(), lines)
    }

    fn report(cpu: Reading, gpu: Reading) -> Vec<u8> {
        let mut v = vec![0];
        v.extend_from_slice(&build_packet(cpu, gpu));
        v
    }

    #[test]
    fn serve_writes_readings_then_blanks_on_stop() {
        let t = TempTree::new();
        t.write("cpu/temp1_input", "44300\n");
        let config = Config {
            cpu: Some(t.path("cpu/temp1_input")),
            gpu: Some(t.path("gpu/missing")),
            interval: Duration::from_millis(20),
        };
        let (written, lines) = serve_for(&t, &config, Duration::from_millis(200));

        let reports: Vec<&[u8]> = written.chunks(13).collect();
        assert!(reports.len() >= 3, "{} reports", reports.len());
        assert!(reports.iter().all(|r| r.len() == 13));
        let (last, readings) = reports.split_last().unwrap();
        assert!(readings.iter().all(|r| *r == report(Some(44.3), None)));
        assert_eq!(
            *last,
            report(None, None),
            "the last report blanks the panel"
        );

        let gpu_lines = lines
            .iter()
            .filter(|l| l.starts_with("gpu sensor:"))
            .count();
        assert_eq!(
            gpu_lines, 1,
            "a persistent failure is logged once: {lines:?}"
        );
        let opened = lines.iter().filter(|l| l.starts_with("opened ")).count();
        assert_eq!(opened, 1, "{lines:?}");
        assert_eq!(lines.last().unwrap(), "stopping; blanking the panel");
    }
}
