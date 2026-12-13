//! Keeps one rpicam-vid process streaming the camera into a pipe. Normally it streams MJPEG and
//! remembers the newest frame for snapshots; while someone watches live view it streams H.264
//! to the video hub instead, and snapshots pause. Unlike starting rpicam-still for each snapshot, the
//! camera keeps running, so exposure and white balance stay settled between uploads.

use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use bytes::Bytes;

use super::h264::AccessUnits;
use super::jpeg::Splitter;
use super::{FrameSource, Paused, Still};
use crate::config::RpicamConfig;
use crate::status::CameraState;

/// Frames skipped after rpicam-vid starts, while auto exposure and white balance settle.
const SETTLE_FRAMES: u64 = 3;
const MAX_RESTART_DELAY: Duration = Duration::from_secs(30);
/// How long rpicam-vid may run without producing a frame before it's restarted. It can stay
/// alive without output, for example retrying a camera that times out or with a stuck encoder.
const MIN_STALL_LIMIT: Duration = Duration::from_secs(30);
const STALL_CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// How long a process may take to end after SIGKILL. One that takes longer is stuck in the
/// kernel, which SIGKILL can't interrupt: a camera driver that hung waiting on the hardware.
const KILL_GRACE: Duration = Duration::from_secs(30);
/// Live frames buffered for a hub that falls behind; beyond this, frames are dropped.
const LIVE_QUEUE: usize = 30;

/// An H.264 stream for live view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LiveStream {
    pub width: u32,
    pub height: u32,
    pub framerate: u32,
    /// Bits per second.
    pub bitrate: u32,
}

#[derive(Clone)]
pub struct Rpicam {
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<State>,
    new_frame: Condvar,
}

#[derive(Default)]
struct State {
    /// Snapshot frames received since this source was created.
    seq: u64,
    /// Snapshot frames received from the current rpicam-vid process.
    since_start: u64,
    latest: Option<Still>,
    /// Why rpicam-vid last stopped, reported when no frames arrive.
    last_error: Option<String>,
    /// Set while someone watches live view.
    live: Option<Live>,
    /// Bumped on every switch between snapshots and live view.
    generation: u64,
    /// The running rpicam-vid process.
    pid: Option<u32>,
    /// When the running process started or last produced a frame.
    last_frame: Option<Instant>,
    /// How long the running process may go without producing a frame.
    stall_limit: Duration,
    /// When the running process was sent SIGKILL for not producing frames.
    killed: Option<Instant>,
    /// The running process outlived SIGKILL; it's never sent another.
    stuck: bool,
    /// When this source started.
    opened: Option<Stamp>,
    /// The newest frame of any process, still or video.
    last_good: Option<Stamp>,
    /// Set by [`Rpicam::shutdown`]: no new process is started.
    stopping: bool,
}

#[derive(Clone, Copy)]
struct Stamp {
    at: Instant,
    wall: SystemTime,
}

impl Stamp {
    fn now() -> Self {
        Self {
            at: Instant::now(),
            wall: SystemTime::now(),
        }
    }
}

/// Whether the camera is producing frames, for the status file.
pub struct Health {
    pub state: CameraState,
    pub message: String,
    /// When the last frame arrived, or when the source started if none has.
    pub last_frame: SystemTime,
}

struct Live {
    /// The generation that started this stream.
    id: u64,
    stream: LiveStream,
    frames: SyncSender<VideoFrame>,
}

/// One access unit of a live stream, and when it was read from the camera.
pub struct VideoFrame {
    pub data: Bytes,
    pub captured: Instant,
}

/// A live stream's frames, and the id that stops it.
pub struct LiveFrames {
    pub id: u64,
    pub frames: Receiver<VideoFrame>,
}

impl Rpicam {
    pub fn start(config: &RpicamConfig) -> Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                opened: Some(Stamp::now()),
                ..State::default()
            }),
            new_frame: Condvar::new(),
        });
        let config = config.clone();
        let thread_shared = Arc::clone(&shared);
        thread::Builder::new()
            .name(format!("rpicam-{}", config.index))
            .spawn(move || supervise(&config, &thread_shared))
            .context("starting the rpicam-vid thread")?;
        let thread_shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("rpicam-watchdog".into())
            .spawn(move || restart_when_stalled(&thread_shared))
            .context("starting the rpicam-vid watchdog thread")?;
        Ok(Self { shared })
    }

    /// Switches the camera to H.264, replacing any stream already running. Snapshots pause until
    /// [`Rpicam::stop_live`] or until the frames are dropped. The video hub is the one caller.
    pub fn start_live(&self, stream: LiveStream) -> LiveFrames {
        let (sender, frames) = mpsc::sync_channel(LIVE_QUEUE);
        let mut state = self.shared.state.lock().unwrap();
        let id = self.shared.switch(&mut state, Some((stream, sender)));
        LiveFrames { id, frames }
    }

    /// Stops rpicam-vid for good and waits up to `timeout` for it to exit, so it releases the
    /// camera before the program ends rather than being killed with it.
    pub fn shutdown(&self, timeout: Duration) {
        let mut state = self.shared.state.lock().unwrap();
        state.stopping = true;
        if let Some(pid) = state.pid {
            // SAFETY: kill only sends a signal. `pid` is our child, cleared under the state lock
            // before the child is reaped, so it can't refer to a reused process id.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        }
        let _ = self
            .shared
            .new_frame
            .wait_timeout_while(state, timeout, |s| s.pid.is_some())
            .unwrap();
    }

    /// Ends live stream `id` and resumes snapshots, unless another stream replaced it already.
    pub fn stop_live(&self, id: u64) {
        let mut state = self.shared.state.lock().unwrap();
        if state.live.as_ref().is_some_and(|live| live.id == id) {
            self.shared.switch(&mut state, None);
        }
    }

    pub fn health(&self) -> Health {
        health(&self.shared.state.lock().unwrap(), Instant::now())
    }
}

fn health(state: &State, now: Instant) -> Health {
    let last = state
        .last_good
        .or(state.opened)
        .expect("set when the source starts");
    let quiet = now.duration_since(last.at) > state.stall_limit.max(MIN_STALL_LIMIT);
    let (camera_state, message) = if state.stuck {
        (CameraState::Stuck, state.last_error.clone())
    } else if !quiet {
        match state.last_good {
            Some(_) => (CameraState::Ok, Some("sending frames".into())),
            None => (
                CameraState::Starting,
                Some("waiting for the first frame".into()),
            ),
        }
    } else {
        (CameraState::NoFrames, state.last_error.clone())
    };
    Health {
        state: camera_state,
        message: message.unwrap_or_else(|| "no frames".into()),
        last_frame: last.wall,
    }
}

impl Shared {
    /// Changes what rpicam-vid streams and returns the new generation. The running process is
    /// stopped and the supervisor starts it again in the new mode.
    fn switch(&self, state: &mut State, live: Option<(LiveStream, SyncSender<VideoFrame>)>) -> u64 {
        state.generation += 1;
        let id = state.generation;
        state.live = live.map(|(stream, frames)| Live { id, stream, frames });
        if let Some(pid) = state.pid {
            // SAFETY: kill only sends a signal. `pid` is our child, cleared under the state lock
            // before the child is reaped, so it can't refer to a reused process id.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        }
        self.new_frame.notify_all();
        id
    }
}

impl FrameSource for Rpicam {
    fn capture(&self, timeout: Duration) -> Result<Arc<[u8]>> {
        let state = self.shared.state.lock().unwrap();
        let after = state.seq;
        let (state, wait) = self
            .shared
            .new_frame
            .wait_timeout_while(state, timeout, |s| {
                s.live.is_none() && (s.seq <= after || s.since_start <= SETTLE_FRAMES)
            })
            .unwrap();
        if state.live.is_some() {
            return Err(Paused.into());
        }
        if wait.timed_out() {
            match &state.last_error {
                Some(error) => bail!("no frame from rpicam-vid within {timeout:?} ({error})"),
                None => bail!("no frame from rpicam-vid within {timeout:?}"),
            }
        }
        Ok(Arc::clone(
            &state.latest.as_ref().expect("a frame arrived").jpeg,
        ))
    }

    fn latest(&self) -> Option<Still> {
        self.shared.state.lock().unwrap().latest.clone()
    }

    fn newer(&self, seq: u64, timeout: Duration) -> Result<Still> {
        let state = self.shared.state.lock().unwrap();
        let (state, wait) = self
            .shared
            .new_frame
            .wait_timeout_while(state, timeout, |s| {
                s.live.is_none() && (s.seq <= seq || s.since_start <= SETTLE_FRAMES)
            })
            .unwrap();
        if state.live.is_some() {
            return Err(Paused.into());
        }
        if wait.timed_out() {
            bail!("no newer still within {timeout:?}");
        }
        Ok(state.latest.clone().expect("a frame arrived"))
    }
}

fn snapshot_args(config: &RpicamConfig) -> Vec<String> {
    #[rustfmt::skip]
    let mode = [
        "--codec", "mjpeg",
        "--width", &config.width.to_string(),
        "--height", &config.height.to_string(),
        "--framerate", &config.framerate.to_string(),
        "--quality", &config.quality.to_string(),
    ];
    args(config, &mode)
}

fn live_args(config: &RpicamConfig, stream: LiveStream) -> Vec<String> {
    let framerate = stream.framerate.to_string();
    #[rustfmt::skip]
    let mode = [
        "--codec", "h264",
        "--profile", "baseline",
        "--level", "4.1",
        // Repeat the parameter sets with every keyframe, and send one every second, so a viewer
        // can start decoding at any point.
        "--inline",
        "--intra", &framerate,
        "--width", &stream.width.to_string(),
        "--height", &stream.height.to_string(),
        "--framerate", &framerate,
        "--bitrate", &stream.bitrate.to_string(),
    ];
    let mut mode = mode.to_vec();
    if !config.live_mode.is_empty() {
        mode.extend(["--mode", &config.live_mode]);
    }
    args(config, &mode)
}

fn args(config: &RpicamConfig, mode: &[&str]) -> Vec<String> {
    #[rustfmt::skip]
    let mut args: Vec<String> = [
        "--camera", &config.index.to_string(),
        "--timeout", "0",
        "--nopreview",
        // Level 1 prints a line per frame, which would flood the journal.
        "--verbose", "0",
    ]
    .map(String::from)
    .into();
    args.extend(mode.iter().map(|s| s.to_string()));
    #[rustfmt::skip]
    args.extend([
        "--rotation".into(), config.rotation.to_string(),
        // Write each frame out whole instead of leaving its tail in stdio's buffer.
        "--flush".into(),
    ]);
    if config.hflip {
        args.push("--hflip".into());
    }
    if config.vflip {
        args.push("--vflip".into());
    }
    if let Some(position) = config.lens_position {
        args.extend(["--autofocus-mode".into(), "manual".into()]);
        args.extend(["--lens-position".into(), position.to_string()]);
    }
    args.extend(config.extra_args.iter().cloned());
    args.extend(["--output".into(), "-".into()]);
    args
}

/// How long a process streaming at `framerate` may go without a frame. Long enough for very low
/// frame rates, and for rpicam-vid to start and produce its first frame.
fn stall_limit(framerate: f32) -> Duration {
    MIN_STALL_LIMIT.max(Duration::from_secs_f32(3.0 / framerate))
}

/// Kills an rpicam-vid that's still running but has stopped producing frames. [`supervise`] then
/// starts a new one, which rebuilds everything a process owns: libcamera's state, the encoder and
/// its device handles. One that outlives SIGKILL is stuck in the kernel; that's reported once,
/// and the reboot watchdog (`prusa-connect-camera watchdog`) takes it from there.
fn restart_when_stalled(shared: &Shared) {
    loop {
        thread::sleep(STALL_CHECK_INTERVAL);
        let mut state = shared.state.lock().unwrap();
        match check_stall(&mut state, Instant::now()) {
            Some(Stall::Kill(pid)) => {
                log::warn!("{}", state.last_error.as_deref().unwrap_or_default());
                // SAFETY: kill only sends a signal. `pid` is our child, cleared under the state
                // lock before the child is reaped, so it can't refer to a reused process id.
                // SIGKILL because a stalled process may not get as far as handling SIGTERM.
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            }
            Some(Stall::Stuck) => {
                log::error!("{}", state.last_error.as_deref().unwrap_or_default());
            }
            None => {}
        }
    }
}

#[derive(Debug, PartialEq)]
enum Stall {
    /// The running process stopped producing frames: kill it.
    Kill(u32),
    /// It outlived SIGKILL.
    Stuck,
}

/// What the watchdog does about the running process at `now`. Records why in `last_error`.
fn check_stall(state: &mut State, now: Instant) -> Option<Stall> {
    let (Some(pid), Some(last_frame)) = (state.pid, state.last_frame) else {
        return None;
    };
    if let Some(killed) = state.killed {
        if state.stuck || now.duration_since(killed) < KILL_GRACE {
            return None;
        }
        state.stuck = true;
        state.last_error = Some(format!(
            "rpicam-vid (pid {pid}) is still there {}s after SIGKILL, so it's stuck in the \
             kernel: the camera driver has hung, and only a reboot clears it",
            KILL_GRACE.as_secs()
        ));
        return Some(Stall::Stuck);
    }
    if now.duration_since(last_frame) <= state.stall_limit {
        return None;
    }
    state.killed = Some(now);
    state.last_error = Some(format!(
        "rpicam-vid is running but sent no frames for {}s; check the camera and its cable",
        state.stall_limit.as_secs()
    ));
    Some(Stall::Kill(pid))
}

/// Runs rpicam-vid for as long as the program runs, restarting it when it stops or when the
/// camera switches between snapshots and live view.
fn supervise(config: &RpicamConfig, shared: &Shared) {
    let mut delay = Duration::from_secs(1);
    loop {
        let (generation, args, frames, limit) = {
            let state = shared.state.lock().unwrap();
            if state.stopping {
                return;
            }
            match &state.live {
                Some(live) => (
                    state.generation,
                    live_args(config, live.stream),
                    Some(live.frames.clone()),
                    stall_limit(live.stream.framerate as f32),
                ),
                None => (
                    state.generation,
                    snapshot_args(config),
                    None,
                    stall_limit(config.framerate),
                ),
            }
        };
        let started = Instant::now();
        let result = stream(&config.command, &args, shared, generation, frames, limit);
        let (switched, stopping) = {
            let mut state = shared.state.lock().unwrap();
            state.since_start = 0;
            (state.generation != generation, state.stopping)
        };
        if stopping {
            return;
        }
        if switched {
            delay = Duration::from_secs(1);
            continue;
        }
        let error = match result {
            Ok(status) => format!("{} stopped ({status})", config.command),
            Err(e) => format!("{e:#}"),
        };
        log::warn!("{error}; restarting it in {delay:?}");
        shared.state.lock().unwrap().last_error = Some(error);
        thread::sleep(delay);
        // A long run means the camera was healthy, so start backing off from scratch.
        delay = if started.elapsed() > Duration::from_secs(60) {
            Duration::from_secs(1)
        } else {
            (delay * 2).min(MAX_RESTART_DELAY)
        };
    }
}

fn stream(
    command: &str,
    args: &[String],
    shared: &Shared,
    generation: u64,
    live: Option<SyncSender<VideoFrame>>,
    stall_limit: Duration,
) -> Result<ExitStatus> {
    let mut cmd = Command::new(command);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped());
    // Have the kernel stop rpicam-vid when the thread that started it ends, so it never keeps
    // holding the camera after this program exits or is killed.
    // SAFETY: prctl is async-signal-safe and touches no memory shared with the parent.
    unsafe {
        cmd.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().with_context(|| format!("starting {command}"))?;
    log::info!("started {command} {}", args.join(" "));
    {
        let mut state = shared.state.lock().unwrap();
        state.pid = Some(child.id());
        state.last_frame = Some(Instant::now());
        state.stall_limit = stall_limit;
        state.killed = None;
        state.stuck = false;
        // The mode changed while this process was starting, so it's already out of date.
        if state.generation != generation {
            let _ = child.kill();
        }
    }

    let stdout = child.stdout.take().expect("stdout is piped");
    let result = match live {
        Some(frames) => read_live(stdout, shared, generation, &frames),
        None => read_snapshots(stdout, shared),
    };
    shared.state.lock().unwrap().pid = None;
    // Wakes a shutdown waiting for the process to exit.
    shared.new_frame.notify_all();
    // Usually a no-op: the stream ends because rpicam-vid exited.
    let _ = child.kill();
    let status = child
        .wait()
        .with_context(|| format!("waiting for {command}"))?;
    result.map(|()| status)
}

fn read_snapshots(mut stdout: impl Read, shared: &Shared) -> Result<()> {
    let mut splitter = Splitter::default();
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = stdout.read(&mut buf).context("reading from rpicam-vid")?;
        if n == 0 {
            return Ok(());
        }
        for frame in splitter.push(&buf[..n]) {
            let mut state = shared.state.lock().unwrap();
            let now = Stamp::now();
            state.seq += 1;
            state.since_start += 1;
            state.latest = Some(Still {
                jpeg: frame.into(),
                seq: state.seq,
                captured: now.at,
                wall: now.wall,
            });
            state.last_frame = Some(now.at);
            state.last_good = Some(now);
            state.last_error = None;
            shared.new_frame.notify_all();
        }
    }
}

fn read_live(
    mut stdout: impl Read,
    shared: &Shared,
    generation: u64,
    frames: &SyncSender<VideoFrame>,
) -> Result<()> {
    let mut units = AccessUnits::default();
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = stdout.read(&mut buf).context("reading from rpicam-vid")?;
        if n == 0 {
            return Ok(());
        }
        for unit in units.push(&buf[..n]) {
            let now = Stamp::now();
            {
                let mut state = shared.state.lock().unwrap();
                state.last_frame = Some(now.at);
                state.last_good = Some(now);
            }
            let frame = VideoFrame {
                data: Bytes::from(unit),
                captured: now.at,
            };
            match frames.try_send(frame) {
                // A hub that falls behind loses frames; the next keyframe recovers its viewers.
                Ok(()) | Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Disconnected(_)) => {
                    // The hub dropped the stream without stopping it; go back to snapshots,
                    // unless another stream has taken over.
                    let mut state = shared.state.lock().unwrap();
                    if state.live.as_ref().is_some_and(|l| l.id == generation) {
                        shared.switch(&mut state, None);
                    }
                    return Ok(());
                }
            }
        }
    }
}

pub fn list_cameras() -> Result<()> {
    let status = Command::new("rpicam-vid")
        .arg("--list-cameras")
        .status()
        .context(
            "running rpicam-vid (on Raspberry Pi OS Lite: sudo apt install rpicam-apps-lite)",
        )?;
    if !status.success() {
        bail!("rpicam-vid --list-cameras failed ({status})");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> RpicamConfig {
        RpicamConfig {
            index: 1,
            rotation: 180,
            lens_position: Some(3.0),
            extra_args: vec!["--denoise".into(), "cdn_off".into()],
            ..RpicamConfig::default()
        }
    }

    #[test]
    fn allows_several_frames_before_calling_a_stall() {
        assert_eq!(stall_limit(1.0), MIN_STALL_LIMIT);
        assert_eq!(stall_limit(12.0), MIN_STALL_LIMIT);
        assert_eq!(stall_limit(0.05), Duration::from_secs(60));
    }

    #[test]
    fn kills_a_stalled_process_once_then_calls_it_stuck() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut state = State {
            pid: Some(42),
            last_frame: Some(start),
            stall_limit: MIN_STALL_LIMIT,
            opened: Some(Stamp::now()),
            ..State::default()
        };
        assert_eq!(check_stall(&mut state, at(10)), None);
        assert_eq!(check_stall(&mut state, at(31)), Some(Stall::Kill(42)));
        assert_eq!(health(&state, at(31)).state, CameraState::NoFrames);
        // It gets time to end, and isn't killed again meanwhile.
        assert_eq!(check_stall(&mut state, at(45)), None);
        assert_eq!(check_stall(&mut state, at(62)), Some(Stall::Stuck));
        assert!(
            state
                .last_error
                .as_deref()
                .unwrap()
                .contains("only a reboot clears it")
        );
        // Said once.
        assert_eq!(check_stall(&mut state, at(600)), None);
        let health = health(&state, at(600));
        assert_eq!(health.state, CameraState::Stuck);
        assert_eq!(health.last_frame, state.opened.unwrap().wall);
    }

    #[test]
    fn reports_whether_frames_arrive() {
        let start = Stamp::now();
        let at = |secs| start.at + Duration::from_secs(secs);
        let mut state = State {
            opened: Some(start),
            ..State::default()
        };
        assert_eq!(health(&state, at(5)).state, CameraState::Starting);
        assert_eq!(health(&state, at(60)).state, CameraState::NoFrames);
        state.last_good = Some(start);
        assert_eq!(health(&state, at(5)).state, CameraState::Ok);
        state.last_error = Some("rpicam-vid stopped (exit status: 255)".into());
        let quiet = health(&state, at(120));
        assert_eq!(quiet.state, CameraState::NoFrames);
        assert_eq!(quiet.message, "rpicam-vid stopped (exit status: 255)");
        assert_eq!(quiet.last_frame, start.wall);
    }

    #[test]
    fn builds_snapshot_arguments() {
        let args = snapshot_args(&config()).join(" ");
        assert!(args.starts_with("--camera 1 --timeout 0 "));
        assert!(args.contains(
            "--codec mjpeg --width 2048 --height 1536 --framerate 1 --quality 50 --rotation 180"
        ));
        assert!(
            args.ends_with(
                "--autofocus-mode manual --lens-position 3 --denoise cdn_off --output -"
            )
        );
        assert!(!args.contains("--hflip"));
    }

    #[test]
    fn builds_live_arguments() {
        let stream = LiveStream {
            width: 1280,
            height: 960,
            framerate: 12,
            bitrate: 2_500_000,
        };
        let args = live_args(&config(), stream).join(" ");
        assert!(args.contains(
            "--codec h264 --profile baseline --level 4.1 --inline --intra 12 --width 1280 \
             --height 960 --framerate 12 --bitrate 2500000 --mode 1640:1232 --rotation 180 --flush"
        ));
        assert!(args.ends_with("--output -"));
    }
}
