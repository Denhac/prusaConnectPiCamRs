//! Reboots the Pi when a camera has failed in a way only a reboot fixes. It runs as root, as the
//! `prusa-connect-camera-watchdog` service, so the camera service itself stays unprivileged.
//!
//! Either of these sets it off:
//! - A thread of the camera service stuck in the kernel (state D) for `stuck_after`. That's what a
//!   hung camera driver looks like: rpicam-vid outlives SIGKILL, and the driver can't be unloaded
//!   or reset while a thread is inside it. This is read from the kernel, not taken from the
//!   camera service.
//! - A camera that has sent no frame for `no_frames_after`, from the camera service's status
//!   file: restarting rpicam-vid hasn't helped. A reboot powers the camera off and on, and
//!   detects it afresh.
//!
//! A reboot that doesn't help makes the next one wait longer ([`BACKOFF`]), so a camera that's
//! dead or unplugged costs a few reboots a day at most. The count starts over once every camera
//! sends frames again.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::status::{self, CameraState, Report};

/// The camera service's cgroup, which lists its threads.
pub const DEFAULT_CGROUP: &str = "/sys/fs/cgroup/system.slice/prusa-connect-camera.service";
/// In the unit's `StateDirectory=`.
pub const DEFAULT_STATE_FILE: &str = "/var/lib/prusa-connect-camera-watchdog/reboots.json";
const CHECK_INTERVAL: Duration = Duration::from_secs(10);
/// How long after the last reboot the next may come, when the last 1, 2, or 3 or more in a row
/// didn't help.
const BACKOFF: [Duration; 3] = [
    Duration::from_secs(3600),
    Duration::from_secs(4 * 3600),
    Duration::from_secs(24 * 3600),
];

pub struct Settings {
    /// Zero turns the check off.
    pub stuck_after: Duration,
    /// Zero turns the check off.
    pub no_frames_after: Duration,
    pub min_uptime: Duration,
    pub dry_run: bool,
    pub status_file: PathBuf,
    pub cgroup: PathBuf,
    pub state_file: PathBuf,
}

/// The reboots this watchdog made. It's kept on disk because the journal may not survive a
/// reboot, so it's also the only record of why the Pi last rebooted.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct History {
    /// How many in a row haven't got every camera going again; zero once they have.
    streak: u32,
    /// When the last one was, in seconds since the Unix epoch; zero for never.
    last: u64,
    /// Why it was made.
    #[serde(default)]
    reason: String,
}

pub fn run(settings: &Settings) -> Result<()> {
    let mut history = load_history(&settings.state_file)?;
    let mut stuck = Stuck::default();
    let mut notes = Note::default();
    let mut errors = Note::default();
    log::info!(
        "watching for camera service threads stuck in the kernel ({}) and cameras without \
         frames ({}){}",
        after(settings.stuck_after),
        after(settings.no_frames_after),
        if settings.dry_run { "; dry run" } else { "" },
    );
    if history.last > 0 {
        let ago = status::unix(SystemTime::now()).saturating_sub(history.last);
        log::info!(
            "it last rebooted the Pi {} ago ({} in a row that didn't help yet): {}",
            ago_text(ago),
            history.streak,
            history.reason
        );
    }
    let proc = Path::new("/proc");
    loop {
        match stuck_threads(&settings.cgroup, proc) {
            Ok(tids) => stuck.update(&tids, Instant::now()),
            Err(e) => errors.say(format!("{e:#}")),
        }
        let report = status::read(&settings.status_file).ok();
        let now = status::unix(SystemTime::now());
        let reason = stuck
            .past(settings.stuck_after, Instant::now())
            .map(|tid| describe_stuck(proc, tid, settings.stuck_after))
            .or_else(|| {
                let report = report.as_ref()?;
                quiet_camera(report, now, settings.no_frames_after)
            });
        let Some(reason) = reason else {
            if history.streak > 0 && stuck.is_empty() && report.as_ref().is_some_and(all_ok) {
                log::info!("every camera sends frames again");
                history.streak = 0;
                if let Err(e) = save_history(&settings.state_file, &history) {
                    errors.say(format!("{e:#}"));
                }
            }
            notes.clear();
            thread::sleep(CHECK_INTERVAL);
            continue;
        };
        match decide(&history, now, uptime()?, settings.min_uptime) {
            Err(wait) => notes.say(format!("{reason}; not rebooting yet: {wait}")),
            Ok(()) if settings.dry_run => notes.say(format!("{reason}; would reboot now")),
            Ok(()) => {
                // Counted first, so that reboots that keep failing still back off.
                let next = History {
                    streak: history.streak + 1,
                    last: now,
                    reason: reason.clone(),
                };
                match save_history(&settings.state_file, &next) {
                    Ok(()) => {
                        history = next;
                        log::error!("{reason}; rebooting");
                        if let Err(e) = reboot(&reason) {
                            log::error!("{e:#}");
                        }
                    }
                    Err(e) => errors.say(format!(
                        "{reason}, but not rebooting, since the reboot can't be counted: {e:#}"
                    )),
                }
            }
        }
        thread::sleep(CHECK_INTERVAL);
    }
}

/// Logs a message once, until it changes or is cleared.
#[derive(Default)]
struct Note(String);

impl Note {
    fn say(&mut self, text: String) {
        if self.0 != text {
            log::warn!("{text}");
            self.0 = text;
        }
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

/// The threads stuck in the kernel at every check, and since when.
#[derive(Default)]
struct Stuck(HashMap<u32, Instant>);

impl Stuck {
    /// Takes the threads stuck now. A thread that isn't is forgotten, so a thread has to be
    /// stuck at every check to count.
    fn update(&mut self, tids: &[u32], now: Instant) {
        self.0.retain(|tid, _| tids.contains(tid));
        for &tid in tids {
            self.0.entry(tid).or_insert(now);
        }
    }

    /// The thread stuck longest, if that's at least `limit`. A zero limit is off.
    fn past(&self, limit: Duration, now: Instant) -> Option<u32> {
        if limit.is_zero() {
            return None;
        }
        self.0
            .iter()
            .filter(|(_, since)| now.duration_since(**since) >= limit)
            .min_by_key(|(_, since)| **since)
            .map(|(tid, _)| *tid)
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// The threads in `cgroup` in uninterruptible sleep (state D), as `proc` describes them. None
/// when the cgroup doesn't exist, because the camera service isn't running.
fn stuck_threads(cgroup: &Path, proc: &Path) -> Result<Vec<u32>> {
    let path = cgroup.join("cgroup.threads");
    let list = match fs::read_to_string(&path) {
        Ok(list) => list,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let stuck = |tid: &u32| {
        fs::read_to_string(proc.join(tid.to_string()).join("stat"))
            .ok()
            .and_then(|stat| parse_stat(&stat).map(|(_, state)| state == 'D'))
            .unwrap_or(false)
    };
    Ok(list
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .filter(stuck)
        .collect())
}

/// The name and state in a `/proc/<pid>/stat` line. The name is in parentheses and may contain
/// any character, parentheses too, so the state follows the last `)`.
fn parse_stat(stat: &str) -> Option<(&str, char)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let name = stat.get(open + 1..close)?;
    let state = stat[close + 1..].trim_start().chars().next()?;
    Some((name, state))
}

fn describe_stuck(proc: &Path, tid: u32, limit: Duration) -> String {
    let dir = proc.join(tid.to_string());
    let name = fs::read_to_string(dir.join("comm")).unwrap_or_default();
    let mut text = format!(
        "thread {tid} ({}) of the camera service has been stuck in the kernel for over {}; \
         the camera driver has hung",
        name.trim(),
        human(limit)
    );
    // Readable by root only. The innermost functions say which driver hung.
    if let Ok(stack) = fs::read_to_string(dir.join("stack")) {
        let functions = stack_functions(&stack);
        if !functions.is_empty() {
            text += &format!(" in {}", functions.join(" < "));
        }
    }
    text
}

/// The innermost function names of a `/proc/<pid>/stack`, whose lines look like
/// `[<0>] vb2_wait_for_all_buffers+0xa0/0x120 [videobuf2_common]`.
fn stack_functions(stack: &str) -> Vec<&str> {
    stack
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .filter_map(|function| function.split('+').next())
        .take(3)
        .collect()
}

/// A camera that has sent no frame for at least `limit`, described. A zero limit is off.
fn quiet_camera(report: &Report, now: u64, limit: Duration) -> Option<String> {
    if limit.is_zero() {
        return None;
    }
    let (id, camera) = report.cameras.iter().find(|(_, camera)| {
        matches!(camera.state, CameraState::NoFrames | CameraState::Stuck)
            && now.saturating_sub(camera.since) >= limit.as_secs()
    })?;
    Some(format!(
        "camera {id} has sent no frame for over {} ({})",
        human(limit),
        camera.message
    ))
}

fn all_ok(report: &Report) -> bool {
    !report.cameras.is_empty()
        && report
            .cameras
            .values()
            .all(|camera| camera.state == CameraState::Ok)
}

/// Whether a reboot may happen `now`, or why it has to wait.
fn decide(
    history: &History,
    now: u64,
    uptime: Duration,
    min_uptime: Duration,
) -> Result<(), String> {
    if uptime < min_uptime {
        return Err(format!(
            "the Pi started less than {} ago",
            human(min_uptime)
        ));
    }
    let Some(index) = history.streak.checked_sub(1) else {
        return Ok(());
    };
    let wait = BACKOFF[(index as usize).min(BACKOFF.len() - 1)];
    if now >= history.last.saturating_add(wait.as_secs()) {
        return Ok(());
    }
    let reboots = match history.streak {
        1 => "the last reboot".to_owned(),
        n => format!("the last {n} reboots"),
    };
    Err(format!(
        "{reboots} didn't fix it, so the next one waits {} after the last",
        human(wait)
    ))
}

fn load_history(path: &Path) -> Result<History> {
    match fs::read(path) {
        Ok(json) => {
            serde_json::from_slice(&json).with_context(|| format!("parsing {}", path.display()))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(History::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Replaces the file through a temporary one, flushed to disk, since a reboot follows.
fn save_history(path: &Path, history: &History) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    let write = || -> io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&serde_json::to_vec(history)?)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    };
    write().with_context(|| format!("writing {}", path.display()))
}

fn uptime() -> Result<Duration> {
    let text = fs::read_to_string("/proc/uptime").context("reading /proc/uptime")?;
    let secs: f64 = text
        .split_whitespace()
        .next()
        .and_then(|secs| secs.parse().ok())
        .context("parsing /proc/uptime")?;
    Ok(Duration::from_secs_f64(secs))
}

fn reboot(reason: &str) -> Result<()> {
    let status = Command::new("systemctl")
        .arg("reboot")
        .arg(format!("--message=prusa-connect-camera-watchdog: {reason}"))
        .status()
        .context("running systemctl reboot")?;
    ensure!(status.success(), "systemctl reboot failed ({status})");
    Ok(())
}

/// Parses a duration such as `90s`, `30m` or `2h`; a bare number is seconds.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let invalid = || format!("{text:?} isn't a duration such as 90s, 30m or 2h");
    let digits = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(digits);
    let number: u64 = number.parse().map_err(|_| invalid())?;
    let scale = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => return Err(invalid()),
    };
    number
        .checked_mul(scale)
        .map(Duration::from_secs)
        .ok_or_else(invalid)
}

fn human(duration: Duration) -> String {
    match duration.as_secs() {
        secs if secs > 0 && secs % 3600 == 0 => format!("{}h", secs / 3600),
        secs if secs > 0 && secs % 60 == 0 => format!("{}m", secs / 60),
        secs => format!("{secs}s"),
    }
}

/// Roughly how long ago `secs` seconds is.
fn ago_text(secs: u64) -> String {
    match secs {
        0..120 => format!("{secs}s"),
        120..7200 => format!("{}m", secs / 60),
        7200..172_800 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

fn after(limit: Duration) -> String {
    if limit.is_zero() {
        "off".into()
    } else {
        format!("reboot after {}", human(limit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::status::CameraStatus;

    fn temp_dir() -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("pcc-watchdog-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reads_a_threads_state() {
        let stat = "818036 (CameraManager) D 2713 2713 2713 0 -1 4195404";
        assert_eq!(parse_stat(stat), Some(("CameraManager", 'D')));
        assert_eq!(parse_stat("7 (a) b)) S 1"), Some(("a) b)", 'S')));
        assert_eq!(parse_stat("garbage"), None);
    }

    #[test]
    fn finds_the_stuck_threads_of_the_cgroup() {
        let dir = temp_dir();
        let (cgroup, proc) = (dir.join("cgroup"), dir.join("proc"));
        assert_eq!(stuck_threads(&cgroup, &proc).unwrap(), Vec::<u32>::new());
        fs::create_dir_all(&cgroup).unwrap();
        fs::write(cgroup.join("cgroup.threads"), "2713\n818036\n9999\n").unwrap();
        for (tid, stat) in [
            (2713, "2713 (prusa-connect-c) S 1"),
            (818036, "818036 (CameraManager) D 2713"),
        ] {
            fs::create_dir_all(proc.join(tid.to_string())).unwrap();
            fs::write(proc.join(tid.to_string()).join("stat"), stat).unwrap();
        }
        // 9999 ended between reading the list and its stat.
        assert_eq!(stuck_threads(&cgroup, &proc).unwrap(), [818036]);
        fs::write(proc.join("818036/comm"), "CameraManager\n").unwrap();
        fs::write(
            proc.join("818036/stack"),
            "[<0>] vb2_wait_for_all_buffers+0xa0/0x120 [videobuf2_common]\n\
             [<0>] bcm2835_isp_node_stop_streaming+0xb0/0x210 [bcm2835_isp]\n\
             [<0>] __vb2_queue_cancel+0x34/0x2e0 [videobuf2_common]\n\
             [<0>] vb2_core_queue_release+0x2c/0x88 [videobuf2_common]\n",
        )
        .unwrap();
        assert_eq!(
            describe_stuck(&proc, 818036, Duration::from_secs(180)),
            "thread 818036 (CameraManager) of the camera service has been stuck in the kernel \
             for over 3m; the camera driver has hung in vb2_wait_for_all_buffers < \
             bcm2835_isp_node_stop_streaming < __vb2_queue_cancel"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn counts_a_thread_only_while_it_stays_stuck() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let limit = Duration::from_secs(180);
        let mut stuck = Stuck::default();
        stuck.update(&[5, 6], at(0));
        stuck.update(&[5, 6], at(100));
        assert_eq!(stuck.past(limit, at(100)), None);
        stuck.update(&[5], at(190));
        assert_eq!(stuck.past(limit, at(190)), Some(5));
        assert_eq!(stuck.past(Duration::ZERO, at(190)), None);
        // Thread 5 got going again, then stuck again: its time starts over.
        stuck.update(&[], at(200));
        assert!(stuck.is_empty());
        stuck.update(&[5], at(210));
        assert_eq!(stuck.past(limit, at(300)), None);
    }

    fn report(cameras: &[(&str, CameraState, u64)]) -> Report {
        let cameras: BTreeMap<_, _> = cameras
            .iter()
            .map(|&(id, state, since)| {
                let message = "rpicam-vid stopped (exit status: 255)".to_owned();
                (
                    id.to_owned(),
                    CameraStatus {
                        state,
                        message,
                        since,
                    },
                )
            })
            .collect();
        Report {
            cameras,
            ..Report::default()
        }
    }

    #[test]
    fn finds_a_camera_without_frames_for_too_long() {
        let limit = Duration::from_secs(1800);
        let quiet = report(&[
            ("cam0", CameraState::Ok, 0),
            ("cam1", CameraState::NoFrames, 1000),
        ]);
        assert_eq!(quiet_camera(&quiet, 2000, limit), None);
        assert_eq!(
            quiet_camera(&quiet, 2800, limit).unwrap(),
            "camera cam1 has sent no frame for over 30m (rpicam-vid stopped (exit status: 255))"
        );
        assert_eq!(quiet_camera(&quiet, 2800, Duration::ZERO), None);
        let stuck = report(&[("cam0", CameraState::Stuck, 1000)]);
        assert!(quiet_camera(&stuck, 2800, limit).is_some());
        let starting = report(&[("cam0", CameraState::Starting, 1000)]);
        assert_eq!(quiet_camera(&starting, 9999, limit), None);
        assert!(!all_ok(&quiet));
        assert!(all_ok(&report(&[("cam0", CameraState::Ok, 0)])));
        assert!(!all_ok(&Report::default()));
    }

    #[test]
    fn backs_off_when_reboots_dont_help() {
        let up = Duration::from_secs(3600);
        let min = Duration::from_secs(600);
        let fresh = History::default();
        assert_eq!(decide(&fresh, 1000, up, min), Ok(()));
        let booting = decide(&fresh, 1000, Duration::from_secs(60), min);
        assert_eq!(booting.unwrap_err(), "the Pi started less than 10m ago");
        let once = History {
            streak: 1,
            last: 1000,
            ..History::default()
        };
        assert!(decide(&once, 1000 + 3599, up, min).is_err());
        assert_eq!(decide(&once, 1000 + 3600, up, min), Ok(()));
        let twice = History {
            streak: 2,
            last: 1000,
            ..History::default()
        };
        assert_eq!(
            decide(&twice, 1000 + 3600, up, min).unwrap_err(),
            "the last 2 reboots didn't fix it, so the next one waits 4h after the last"
        );
        let often = History {
            streak: 9,
            last: 1000,
            ..History::default()
        };
        assert!(decide(&often, 1000 + 23 * 3600, up, min).is_err());
        assert_eq!(decide(&often, 1000 + 24 * 3600, up, min), Ok(()));
    }

    #[test]
    fn remembers_its_reboots() {
        let dir = temp_dir();
        let path = dir.join("reboots.json");
        assert_eq!(load_history(&path).unwrap(), History::default());
        let history = History {
            streak: 2,
            last: 1_797_200_000,
            reason: "camera cam0 has sent no frame for over 30m".into(),
        };
        save_history(&path, &history).unwrap();
        assert_eq!(load_history(&path).unwrap(), history);
        // The file the first version wrote, without a reason.
        fs::write(&path, r#"{"streak":1,"last":1797199005}"#).unwrap();
        assert_eq!(load_history(&path).unwrap().streak, 1);
        fs::write(&path, "nonsense").unwrap();
        assert!(load_history(&path).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parses_durations() {
        assert_eq!(parse_duration("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_duration("90"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_duration("30m"), Ok(Duration::from_secs(1800)));
        assert_eq!(parse_duration("2h"), Ok(Duration::from_secs(7200)));
        assert_eq!(parse_duration("0"), Ok(Duration::ZERO));
        assert!(parse_duration("").is_err());
        assert!(parse_duration("3 m").is_err());
        assert!(parse_duration("1d").is_err());
        assert_eq!(human(Duration::from_secs(180)), "3m");
        assert_eq!(human(Duration::from_secs(86400)), "24h");
        assert_eq!(human(Duration::from_secs(90)), "90s");
        assert_eq!(ago_text(45), "45s");
        assert_eq!(ago_text(600), "10m");
        assert_eq!(ago_text(3 * 86_400), "3d");
    }
}
