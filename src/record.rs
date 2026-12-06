//! Recording what the glasses show (`--record`, `xr-warp --record-toggle`).
//!
//! Two views:
//! - raw: the glasses' own frame, as drawn for the head pose (before the glasses' late warp and lens
//!   correction, which a flat video doesn't want), without the record rows. Every small head movement
//!   is in it.
//! - smooth (the default): the same space drawn a second time for the video, from a camera that follows
//!   the head's gaze eased (no roll, so it stays level), a little wider than the glasses, 16:9.
//!
//! The renderer copies each frame into a ring of pixel buffers and hands it over a couple of frames
//! later, when the GPU is done (`Renderer::capture`), so the glasses' frame never waits on it. A thread
//! pipes the frames to ffmpeg (VAAPI HEVC, else x264), filling gaps by repeating the last frame so the
//! video keeps real time; when it falls behind, frames are dropped before mapping GPU memory.

use crate::render::{Renderer, Scene};
use anyhow::{bail, Context, Result};
use glam::DQuat;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum View {
    Raw,
    Smooth,
}

impl View {
    pub fn parse(s: &str) -> Option<View> {
        match s {
            "raw" => Some(View::Raw),
            "smooth" => Some(View::Smooth),
            _ => None,
        }
    }
    fn name(self) -> &'static str {
        match self {
            View::Raw => "raw",
            View::Smooth => "smooth",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    pub view: View,
    /// Frames per second of the video; 0: the view's default (raw 60, smooth 30).
    pub fps: u32,
    /// The desktop's sound too (what the default output plays). On by default.
    pub audio: bool,
    /// Where (a file, or a directory for a dated name); None: ~/Videos.
    pub path: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        Options { view: View::Smooth, fps: 0, audio: true, path: None }
    }
}

/// The smooth view: 16:9 at this size, this much wider than the glasses.
const SMOOTH_SIZE: (u32, u32) = (1920, 1080);
const SMOOTH_WIDER: f64 = 1.3;
/// How long the camera takes to follow (each of two cascaded easings), seconds.
const SMOOTH_TAU: f64 = 0.18;
const QUEUE_CAP: usize = 3;

/// Recording on or off for a run, and what was asked of it.
pub struct Session {
    opts: Options,
    active: Option<Recorder>,
    /// Recordings stopped, ffmpeg still finishing them.
    finishing: Vec<JoinHandle<()>>,
    camera: Camera,
}

impl Session {
    pub fn new(opts: Options) -> Session {
        Session { opts, active: None, finishing: Vec::new(), camera: Camera::default() }
    }

    /// Starts recording in `view` (else the run's), with sound per `audio` (else the run's).
    pub fn start(&mut self, view: Option<View>, audio: Option<bool>, frame: (u32, u32)) -> Result<PathBuf> {
        if let Some(a) = &self.active {
            bail!("already recording {}", a.path.display());
        }
        let view = view.unwrap_or(self.opts.view);
        let audio = audio.unwrap_or(self.opts.audio);
        let fps = if self.opts.fps > 0 { self.opts.fps } else if view == View::Raw { 60 } else { 30 };
        let path = file_path(self.opts.path.as_deref())?;
        self.camera = Camera::default();
        let rec = Recorder::start(path.clone(), view, fps, audio, frame)?;
        eprintln!("[record] {} view, {fps} fps{}, to {}", view.name(), if audio { ", with sound" } else { "" }, path.display());
        crate::status::set(&[("recording", serde_json::json!(path.display().to_string())), ("recording_view", serde_json::json!(view.name()))]);
        self.active = Some(rec);
        Ok(path)
    }

    /// Stops recording (ffmpeg finishes the file on its own thread); the file.
    pub fn stop(&mut self, r: &mut Renderer) -> Option<PathBuf> {
        let rec = self.active.take()?;
        r.capture_stop();
        let path = rec.path.clone();
        let dropped = rec.dropped.load(Ordering::Relaxed);
        eprintln!("[record] stopped: {}{}", path.display(), if dropped > 0 { format!(" ({dropped} frames dropped)") } else { String::new() });
        self.finishing.push(rec.finish());
        self.finishing.retain(|h| !h.is_finished());
        crate::status::set(&[("recording", serde_json::Value::Null), ("recording_view", serde_json::Value::Null)]);
        Some(path)
    }

    /// A ctl request: `record [raw|smooth] [audio|mute]` starts recording (that view, with or without
    /// sound) or, while recording, stops; `record stop` only stops.
    pub fn command(&mut self, r: &mut Renderer, words: &[&str]) -> String {
        if self.active.is_some() || words.first() == Some(&"stop") {
            return match self.stop(r) {
                Some(p) => format!("ok: saved {}", p.display()),
                None => "ok: not recording".into(),
            };
        }
        let (mut view, mut audio) = (None, None);
        for w in words {
            match *w {
                "audio" => audio = Some(true),
                "mute" => audio = Some(false),
                w => match View::parse(w) {
                    Some(v) => view = Some(v),
                    None => return "error: record [raw|smooth] [audio|mute] | record stop".into(),
                },
            }
        }
        match self.start(view, audio, (r.width, r.height)) {
            Ok(p) => format!("ok: recording {}", p.display()),
            Err(e) => format!("error: {e:#}"),
        }
    }

    /// After the glasses' frame is drawn: takes this frame for the video when one is due, and hands on
    /// the frames the GPU has finished. `head` is the pose the glasses' frame was drawn from, `tan`
    /// its half-angle tangents, `t_ns` its time (CLOCK_MONOTONIC).
    pub fn frame(&mut self, r: &mut Renderer, scene: &Scene, head: DQuat, tan: (f64, f64), t_ns: u64) {
        let Some(rec) = &mut self.active else { return };
        if rec.failed.load(Ordering::Relaxed) {
            eprintln!("[record] the encoder stopped; recording ends");
            self.stop(r);
            return;
        }
        let view = match rec.view {
            View::Raw => None,
            View::Smooth => {
                let cam = self.camera.follow(head, t_ns as f64 / 1e9);
                let tx = tan.0 * SMOOTH_WIDER;
                Some((cam, (tx, tx * SMOOTH_SIZE.1 as f64 / SMOOTH_SIZE.0 as f64)))
            }
        };
        let due = rec.due(t_ns);
        let size = rec.size;
        let in_flight = rec.in_flight.clone();
        let ready = rec.ready.clone();
        if let Err(e) = r.capture(
            scene,
            view,
            size,
            due.then_some(t_ns),
            || ready.load(Ordering::Acquire) && in_flight.load(Ordering::Acquire) < QUEUE_CAP,
            |t, px| match px {
                Some(bytes) => rec.push(t, bytes),
                None => {
                    if rec.ready.load(Ordering::Relaxed) {
                        rec.dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
            },
        ) {
            eprintln!("[record] capture: {e:#}; recording ends");
            self.stop(r);
        }
    }

    /// Stops, and waits for ffmpeg to finish every file.
    pub fn finish(mut self, r: &mut Renderer) {
        self.stop(r);
        for h in self.finishing.drain(..) {
            let _ = h.join();
        }
    }
}

/// The smooth view's camera: the gaze (yaw, pitch) eased twice over, no roll.
#[derive(Default)]
struct Camera {
    state: Option<[(f64, f64); 2]>,
    t: f64,
}

impl Camera {
    fn follow(&mut self, head: DQuat, t: f64) -> DQuat {
        let (yaw, pitch) = crate::gaze(head);
        let pitch = pitch.clamp(-80.0, 80.0);
        let s = self.state.get_or_insert([(yaw, pitch); 2]);
        let a = 1.0 - (-(t - self.t).clamp(0.0, 0.5) / SMOOTH_TAU).exp();
        self.t = t;
        // Yaw eases the short way round.
        let ease = |from: (f64, f64), to: (f64, f64)| {
            let dy = (to.0 - from.0 + 540.0).rem_euclid(360.0) - 180.0;
            (from.0 + dy * a, from.1 + (to.1 - from.1) * a)
        };
        s[0] = ease(s[0], (yaw, pitch));
        s[1] = ease(s[1], s[0]);
        let (y, p) = s[1];
        DQuat::from_axis_angle(glam::DVec3::Y, (-y).to_radians()) * DQuat::from_axis_angle(glam::DVec3::X, p.to_radians())
    }
}

/// One recording: the frames' way to ffmpeg.
struct Recorder {
    path: PathBuf,
    view: View,
    size: (u32, u32),
    fps: u32,
    frames: SyncSender<(u64, Vec<u8>)>,
    /// Buffers back from the writer, to fill again.
    spare: Receiver<Vec<u8>>,
    /// Locally retained spare when a send drops, avoiding reallocating 8-9 MB.
    local_spare: Vec<Vec<u8>>,
    in_flight: Arc<AtomicUsize>,
    /// Becomes true once VAAPI/sound probing finishes and ffmpeg is listening.
    ready: Arc<AtomicBool>,
    /// The first frame's time, and the last slot (1/fps) a frame was taken for.
    t0: Option<u64>,
    last_slot: Option<u64>,
    dropped: Arc<AtomicU64>,
    failed: Arc<AtomicBool>,
    writer: JoinHandle<()>,
}

impl Recorder {
    /// `frame`: the glasses' frame size (the raw view's).
    fn start(path: PathBuf, view: View, fps: u32, audio: bool, frame: (u32, u32)) -> Result<Recorder> {
        let size = match view {
            View::Raw => frame,
            View::Smooth => SMOOTH_SIZE,
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;
        }
        let (frames, rx) = sync_channel::<(u64, Vec<u8>)>(QUEUE_CAP);
        let (spare_tx, spare) = channel();
        let failed = Arc::new(AtomicBool::new(false));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let ready = Arc::new(AtomicBool::new(false));
        let bytes = (size.0 * size.1 * 4) as usize;
        let local_spare = (0..QUEUE_CAP + 1).map(|_| Vec::with_capacity(bytes)).collect();
        let writer = {
            let (path, failed, in_flight, ready) = (path.clone(), failed.clone(), in_flight.clone(), ready.clone());
            std::thread::Builder::new().name("xr.record".into()).spawn(move || {
                if let Err(e) = write(&path, size, fps, audio, rx, spare_tx, in_flight, ready) {
                    eprintln!("[record] {}: {e:#}", path.display());
                    failed.store(true, Ordering::Relaxed);
                }
            })?
        };
        Ok(Recorder {
            path,
            view,
            size,
            fps,
            frames,
            spare,
            local_spare,
            in_flight,
            ready,
            t0: None,
            last_slot: None,
            dropped: Arc::new(AtomicU64::new(0)),
            failed,
            writer,
        })
    }

    /// Whether a frame at `t_ns` starts a new slot of the video.
    fn due(&mut self, t_ns: u64) -> bool {
        if !self.ready.load(Ordering::Acquire) {
            return false;
        }
        let t0 = *self.t0.get_or_insert(t_ns);
        let slot = t_ns.saturating_sub(t0) * self.fps as u64 / 1_000_000_000;
        if self.last_slot.is_some_and(|l| slot <= l) {
            return false;
        }
        self.last_slot = Some(slot);
        true
    }

    /// A finished frame (top row first, RGBX): copied, and on to the writer if it keeps up.
    fn push(&mut self, t_ns: u64, px: &[u8]) {
        let mut buf = self.local_spare.pop().or_else(|| self.spare.try_recv().ok()).unwrap_or_else(|| Vec::with_capacity(px.len()));
        buf.clear();
        buf.extend_from_slice(px);
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        match self.frames.try_send((t_ns, buf)) {
            Ok(()) => {}
            Err(TrySendError::Full((_, buf))) => {
                self.in_flight.fetch_sub(1, Ordering::AcqRel);
                if self.local_spare.len() <= QUEUE_CAP {
                    self.local_spare.push(buf);
                }
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {
                self.in_flight.fetch_sub(1, Ordering::AcqRel);
                self.failed.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Ends the input; the writer thread finishes the file.
    fn finish(self) -> JoinHandle<()> {
        drop(self.frames);
        self.writer
    }
}

/// The writer thread: probes VAAPI/sound off the render thread, then feeds ffmpeg in real time.
#[allow(clippy::too_many_arguments)]
fn write(
    path: &std::path::Path,
    size: (u32, u32),
    fps: u32,
    want_audio: bool,
    rx: Receiver<(u64, Vec<u8>)>,
    spare: Sender<Vec<u8>>,
    in_flight: Arc<AtomicUsize>,
    ready: Arc<AtomicBool>,
) -> Result<()> {
    let audio = want_audio && sound_server();
    let vaapi = vaapi();
    let spawned = crate::monotonic_ns();
    let mut child = ffmpeg(path, size, fps, audio, vaapi)?;
    let mut stdin = child.stdin.take().context("ffmpeg's stdin")?;
    ready.store(true, Ordering::Release);
    // With sound the video starts where the sound does (ffmpeg starts each input at 0): when ffmpeg
    // starts listening, AUDIO_START after it starts. Frames from before then are left out.
    let start = audio.then_some(spawned + AUDIO_START_NS);
    let mut t0 = start;
    let mut written: u64 = 0;
    let mut result = Ok(());
    for (t, buf) in rx {
        in_flight.fetch_sub(1, Ordering::AcqRel);
        if start.is_some_and(|s| t < s) {
            let _ = spare.send(buf);
            continue;
        }
        let t0 = *t0.get_or_insert(t);
        let slot = (t.saturating_sub(t0) as f64 * fps as f64 / 1e9).round() as u64;
        // Real time: a frame for every slot up to this one (a gap repeats the frame), none early.
        // A gap longer than 10 s (a stall) is skipped rather than filled.
        if slot > written + 10 * fps as u64 {
            written = slot;
        }
        while written <= slot {
            if let Err(e) = stdin.write_all(&buf) {
                result = Err(anyhow::Error::new(e).context("ffmpeg stopped taking frames"));
                break;
            }
            written += 1;
        }
        if result.is_err() {
            break;
        }
        let _ = spare.send(buf);
    }
    drop(stdin);
    let status = finish_ffmpeg(&mut child)?;
    result?;
    if !status.success() {
        bail!("ffmpeg ended with {status}");
    }
    eprintln!("[record] saved {} ({:.1} s)", path.display(), written as f64 / fps as f64);
    Ok(())
}

/// When ffmpeg is listening to the sound after it starts (measured: it opens the input ~50 ms in, the
/// first sound comes ~140 ms in).
const AUDIO_START_NS: u64 = 100_000_000;

/// Waits for ffmpeg to finish the file after its input ended; one that doesn't within 5 s is asked to
/// stop (SIGINT: it still finishes the file), then after 3 s more killed.
fn finish_ffmpeg(child: &mut Child) -> Result<std::process::ExitStatus> {
    let begun = std::time::Instant::now();
    let mut asked = false;
    loop {
        if let Some(st) = child.try_wait().context("waiting for ffmpeg")? {
            return Ok(st);
        }
        let waited = begun.elapsed().as_secs_f64();
        if !asked && waited > 5.0 {
            eprintln!("[record] ffmpeg hasn't finished: asking it to stop");
            unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
            asked = true;
        } else if waited > 8.0 {
            let _ = child.kill();
            return child.wait().context("waiting for ffmpeg");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Whether a sound server answers (else recordings go without sound).
fn sound_server() -> bool {
    static FOUND: OnceLock<bool> = OnceLock::new();
    *FOUND.get_or_init(|| {
        let ok = Command::new("pactl").arg("info").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        if !ok {
            eprintln!("[record] no sound server (pactl info failed): recording without sound");
        }
        ok
    })
}

fn ffmpeg(path: &std::path::Path, size: (u32, u32), fps: u32, audio: bool, vaapi: Option<&str>) -> Result<Child> {
    let mut c = Command::new("ffmpeg");
    c.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
    if let Some(dev) = vaapi {
        c.args(["-init_hw_device", &format!("vaapi=va:{dev}"), "-filter_hw_device", "va"]);
    }
    c.args(["-f", "rawvideo", "-pix_fmt", "rgb0", "-s", &format!("{}x{}", size.0, size.1), "-framerate", &fps.to_string(), "-thread_queue_size", "16", "-i", "pipe:0"]);
    if audio {
        // -shortest: the sound never ends on its own, so the file ends with the video.
        c.args(["-f", "pulse", "-thread_queue_size", "1024", "-i", "@DEFAULT_MONITOR@", "-map", "0:v", "-map", "1:a", "-c:a", "aac", "-b:a", "160k", "-shortest"]);
    }
    if vaapi.is_some() {
        c.args(["-vf", "hwupload,scale_vaapi=format=nv12", "-c:v", "hevc_vaapi", "-qp", "22"]);
    } else {
        c.args(["-vf", "format=yuv420p", "-c:v", "libx264", "-preset", "veryfast", "-crf", "20"]);
    }
    // Fragmented: a recording cut short (a crash) still plays.
    c.args(["-movflags", "+frag_keyframe+empty_moov+default_base_moof"]);
    c.arg(path);
    // Its own process group: Ctrl+C reaches xr-warp, which then ends the input and lets ffmpeg finish.
    use std::os::unix::process::CommandExt;
    c.process_group(0).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::inherit());
    c.spawn().context("starting ffmpeg (is it installed?)")
}

/// The render node VAAPI encodes HEVC on, discovered across `/dev/dri/renderD*` and tried once.
fn vaapi() -> Option<&'static str> {
    static FOUND: OnceLock<Option<String>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            let mut nodes: Vec<String> = std::fs::read_dir("/dev/dri")
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    n.starts_with("renderD").then(|| format!("/dev/dri/{n}"))
                })
                .collect();
            nodes.sort();
            for dev in nodes {
                let ok = Command::new("ffmpeg")
                    .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-init_hw_device", &format!("vaapi=va:{dev}"), "-filter_hw_device", "va"])
                    .args(["-f", "lavfi", "-i", "color=s=256x256:d=0.1", "-vf", "format=rgb0,hwupload,scale_vaapi=format=nv12", "-c:v", "hevc_vaapi", "-f", "null", "-"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                if ok {
                    return Some(dev);
                }
            }
            eprintln!("[record] no VAAPI HEVC encoder: encoding with x264 instead");
            None
        })
        .as_deref()
}

/// The file to record to: `want` if it names a file, else a dated name in `want` (a directory) or in
/// ~/Videos.
fn file_path(want: Option<&std::path::Path>) -> Result<PathBuf> {
    if let Some(w) = want {
        if !w.is_dir() && w.extension().is_some() {
            return Ok(unused(w.to_path_buf()));
        }
    }
    let dir = match want {
        Some(w) => w.to_path_buf(),
        None => {
            let home = PathBuf::from(std::env::var("HOME").context("no HOME")?);
            std::env::var_os("XDG_VIDEOS_DIR").map(PathBuf::from).unwrap_or_else(|| home.join("Videos"))
        }
    };
    Ok(unused(dir.join(format!("xr-warp-{}.mp4", local_time("%Y-%m-%d_%H-%M-%S")))))
}

/// `p`, or when that exists `name-2.ext`, `name-3.ext`, …: a recording never overwrites another.
fn unused(p: PathBuf) -> PathBuf {
    if !p.exists() {
        return p;
    }
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (2..).map(|n| p.with_file_name(format!("{stem}-{n}{ext}"))).find(|c| !c.exists()).unwrap()
}

fn local_time(fmt: &str) -> String {
    let fmt = std::ffi::CString::new(fmt).unwrap();
    let mut buf = [0u8; 64];
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        let n = libc::strftime(buf.as_mut_ptr().cast(), buf.len(), fmt.as_ptr(), &tm);
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }
}
