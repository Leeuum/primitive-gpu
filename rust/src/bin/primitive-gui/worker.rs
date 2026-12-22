//! The worker: one thread that owns the GPU, the loaded file and all the
//! job state. The web server sends it commands and shows what it publishes.

use crate::export::{self, FileWriter, Naming, Payload};
use crate::recipe;
use crate::video::{self, VideoInfo};
use image::codecs::jpeg::JpegEncoder;
use primitive_gpu::core::Metric;
use primitive_gpu::load;
use primitive_gpu::constraints::{AngleRule, Constraints, Detail, Mask};
use primitive_gpu::model::{self, Model, SearchConfig};
use primitive_gpu::shapes::Shape;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tiny_skia::Pixmap;
use tokio::sync::{oneshot, watch};

/// Long side of the live picture. The output size is separate: shapes are
/// stored and redrawn at any size on export.
const PREVIEW: u32 = 1024;
/// Most pictures and status messages sent per second.
const PUBLISH_EVERY: Duration = Duration::from_millis(50);
/// Largest temp file for decoded video frames.
const MAX_DECODE_BYTES: f64 = 4.0e9;

/// Settings that can have keyframes on the shape timeline of a still
/// picture. "mask" is the painted area.
const KEYABLE: &[&str] = &[
    "mode", "alpha", "c_angle", "c_angle_deg", "c_angle_step", "c_x", "c_y", "c_min_size", "c_max_size", "c_shrink", "c_min_ratio",
    "c_max_ratio", "c_grid", "c_area", "chains", "random", "age", "k", MASK_KEY,
];
const MASK_KEY: &str = "mask";
/// Number settings that change smoothly from one keyframe to the next. The
/// other settings keep the value of the last keyframe until the next one.
const BLENDED: &[&str] = &[
    "alpha", "c_angle_deg", "c_angle_step", "c_x", "c_y", "c_min_size", "c_max_size", "c_min_ratio", "c_max_ratio", "c_grid", "chains",
    "random", "age", "k",
];
/// For these settings 0 means "off", so there is no smooth change to or
/// from 0.
const OFF_AT_ZERO: &[&str] = &["alpha", "c_min_size", "c_max_size", "c_min_ratio", "c_max_ratio", "c_grid"];

/// A painted area: width, height, gray values.
type MaskData = (usize, usize, Vec<u8>);

/// Long side of the stored masks of a mask file. They are stretched to the
/// working size, so a new working size does not read the file again.
const MASK_SIZE: u32 = 512;

/// A mask video or mask pictures, all read: picture N is the mask of video
/// frame N. White = the marked area. It replaces the painted area.
struct MaskFile {
    name: String,
    /// The masks, one gray byte per pixel, one after the other.
    raw: PathBuf,
    w: usize,
    h: usize,
    count: usize,
}

/// A mask file that is being read.
struct MaskDecode {
    job: Decoder,
    name: String,
    raw: PathBuf,
    w: u32,
    h: u32,
    expected: f64,
    /// An uploaded file or folder, deleted after reading. None = the
    /// user's own files, which are only read.
    owned: Option<PathBuf>,
}

/// Where an area comes from.
#[derive(PartialEq)]
enum AreaSource {
    Painted(MaskData),
    /// This picture of the mask file.
    File { index: usize, invert: bool },
}

/// The area in the form the search uses, kept until it changes.
struct BuiltArea {
    source: AreaSource,
    /// Mask file: nothing is allowed, so the frame gets no new shapes.
    empty: bool,
    size: (i32, i32),
    detail: bool,
    mask: Option<Arc<Mask>>,
    detail_map: Option<Arc<Detail>>,
}

/// The value `t` of the way (0 to 1) from key value `a` to key value `b`.
/// None when this setting does not change smoothly.
fn blend(field: &str, a: &serde_json::Value, b: &serde_json::Value, t: f64) -> Option<serde_json::Value> {
    if !BLENDED.contains(&field) {
        return None;
    }
    let (x, y) = (a.as_f64()?, b.as_f64()?);
    if OFF_AT_ZERO.contains(&field) && (x == 0.0 || y == 0.0) {
        return None;
    }
    let v = x + (y - x) * t;
    Some(if a.is_f64() { json!((v * 100.0).round() / 100.0) } else { json!(v.round() as i64) })
}

/// The keyframes of one setting. A key at shape N is used from the moment
/// N shapes are on the picture. Between two keys a number setting changes
/// smoothly (see `blend`). For "mask" a value is a place in
/// `Worker::key_masks`.
struct Track {
    /// The value before the first key: the one the build started with.
    start: serde_json::Value,
    keys: std::collections::BTreeMap<usize, serde_json::Value>,
    /// False when the user turned the smooth change off: the value jumps
    /// at each key.
    smooth: bool,
}

impl Track {
    fn value_at(&self, field: &str, n: usize) -> serde_json::Value {
        let Some((&at, value)) = self.keys.range(..=n).next_back() else { return self.start.clone() };
        let Some((&next, to)) = self.keys.range(n + 1..).next() else { return value.clone() };
        if !self.smooth {
            return value.clone();
        }
        blend(field, value, to, (n - at) as f64 / (next - at) as f64).unwrap_or_else(|| value.clone())
    }

    /// The first shape that a change to the key at `at` can affect: a
    /// smooth change starts at the key before it.
    fn affected_from(&self, field: &str, at: usize) -> usize {
        match self.keys.range(..at).next_back() {
            Some((&before, _)) if self.smooth && BLENDED.contains(&field) => before,
            _ => at,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub count: usize,
    /// Stop a picture early once this share of its contrast is matched,
    /// in percent (see `Settings::done`). 0 = off.
    pub stop_match: f64,
    /// Lowest score that `stop_match` asks for, whatever the picture's
    /// contrast. 0 = off.
    pub stop_floor: f64,
    /// Fewest shapes before `stop_match` may stop a picture.
    pub min_count: usize,
    pub mode: i32,
    pub alpha: i32,
    /// Hex color, or empty for the average color of the picture.
    pub background: String,
    pub work_size: u32,
    /// Long side of exports and renders. Worked out from `out_preset` by
    /// the program; the page does not set it.
    pub out_size: u32,
    /// "source", "720", "1080", "1440", "2160" or "custom".
    pub out_preset: String,
    /// Box for "custom": the picture fits inside it.
    pub out_w: u32,
    pub out_h: u32,
    /// Export file type, one of `export::IMAGE_FORMATS` or `VIDEO_FORMATS`.
    pub export_fmt: String,
    /// File name pattern with tags such as {name} and {frame}.
    pub name_pattern: String,
    /// Digits of {frame}, padded with zeros.
    pub frame_digits: u32,
    /// Number of the first frame.
    pub frame_start: u64,
    /// Frame rate of an image sequence.
    pub seq_fps: f64,
    pub chains: usize,
    pub random: usize,
    pub age: usize,
    pub k: usize,
    /// Empty for a seed from the clock.
    pub seed: String,
    /// Video: each frame starts from the previous frame's picture.
    pub build_on: bool,
    /// Video "reuse" mode: each frame starts with the previous frame's
    /// shapes, each with a new color, and keeps the ones that still help.
    /// Off when `build_on` is on.
    pub reuse: bool,
    /// "Reuse" mode: how new shapes are added after the reused ones.
    /// "topup": until the frame has the full shape count again. "fixed":
    /// `reuse_new` new shapes per frame.
    pub reuse_add: String,
    /// "Reuse" mode with "fixed": new shapes per frame.
    pub reuse_new: usize,
    /// "Reuse" mode: each reused shape first tries small moves, so it
    /// follows the motion.
    pub reuse_nudge: bool,
    /// "Build on" mode: each frame is built for exactly its own length of
    /// time (1 / frame rate), so the build runs at playback speed.
    pub realtime: bool,
    /// "Build on" and "reuse" modes: a second thread saves the picture of
    /// each finished frame (see `FrameSaver`), so building does not wait.
    pub bg_save: bool,
    /// "Build on" mode: the first frame is drawn on top of the last
    /// frame's picture, so the video joins up when it plays in a loop.
    pub loop_video: bool,
    /// How the gap to the original is counted: "squared" or "plain".
    pub metric: String,
    /// Shape rules (creative constraints). Direction: "free", "fixed",
    /// "steps", "toward" or "around".
    pub c_angle: String,
    pub c_angle_deg: f64,
    pub c_angle_step: f64,
    /// The spot for "toward" and "around", in percent of width and height.
    pub c_x: f64,
    pub c_y: f64,
    /// Smallest and largest shape in percent of the long side. 0 = off.
    pub c_min_size: f64,
    pub c_max_size: f64,
    /// The largest size falls to the smallest over `count` shapes.
    pub c_shrink: bool,
    /// Limits for long side / short side. 0 = off.
    pub c_min_ratio: f64,
    pub c_max_ratio: f64,
    /// Grid cells along the long side. 0 = off.
    pub c_grid: u32,
    /// What the painted area means: "only" (shapes stay inside it) or
    /// "detail" (small shapes inside it, big shapes in the rest).
    pub c_area: String,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            count: 250,
            stop_match: 0.0,
            stop_floor: 0.01,
            min_count: 0,
            mode: 1,
            alpha: 128,
            background: String::new(),
            work_size: 256,
            out_size: 1024,
            out_preset: "source".into(),
            out_w: 1920,
            out_h: 1080,
            export_fmt: "png".into(),
            name_pattern: "{name}-{shapes}_{frame}".into(),
            frame_digits: 4,
            frame_start: 1,
            seq_fps: 24.0,
            chains: 16,
            random: 1000,
            age: 100,
            k: 64,
            seed: String::new(),
            build_on: false,
            reuse: false,
            reuse_add: "topup".into(),
            reuse_new: 25,
            reuse_nudge: true,
            realtime: false,
            bg_save: false,
            loop_video: false,
            metric: "squared".into(),
            c_angle: "free".into(),
            c_angle_deg: 0.0,
            c_angle_step: 45.0,
            c_x: 50.0,
            c_y: 50.0,
            c_min_size: 0.0,
            c_max_size: 0.0,
            c_shrink: false,
            c_min_ratio: 0.0,
            c_max_ratio: 0.0,
            c_grid: 0,
            c_area: "only".into(),
        }
    }
}

impl Settings {
    /// The score at which `stop_match` stops a picture of this contrast,
    /// or None when it is off. The floor keeps a nearly flat picture from
    /// taking shapes that only chase noise.
    fn stop_score(&self, contrast: f64) -> Option<f64> {
        (self.stop_match > 0.0).then(|| (contrast * (1.0 - self.stop_match / 100.0)).max(self.stop_floor))
    }

    /// True when a picture with `n` shapes, this score and this contrast
    /// needs no more shapes: it has the shape limit, or it has the fewest
    /// shapes and its score is at or below `stop_score`.
    fn done(&self, n: usize, score: Option<f64>, contrast: f64) -> bool {
        let reached = || matches!((score, self.stop_score(contrast)), (Some(sc), Some(t)) if sc <= t);
        n >= self.count || (n >= self.min_count && reached())
    }

    fn clamped(mut self) -> Settings {
        self.count = self.count.clamp(1, 100_000);
        self.min_count = self.min_count.min(100_000);
        if !(self.stop_match > 0.0 && self.stop_match < 100.0) {
            self.stop_match = 0.0;
        }
        if !(self.stop_floor >= 0.0 && self.stop_floor < 1.0) {
            self.stop_floor = 0.0;
        }
        self.mode = self.mode.clamp(0, 8);
        self.alpha = self.alpha.clamp(0, 255);
        self.work_size = self.work_size.clamp(16, 2048);
        self.out_size = self.out_size.clamp(16, 16384);
        if !["source", "720", "1080", "1440", "2160", "custom"].contains(&self.out_preset.as_str()) {
            self.out_preset = "source".into();
        }
        self.out_w = self.out_w.clamp(16, 16384);
        self.out_h = self.out_h.clamp(16, 16384);
        self.name_pattern = self.name_pattern.chars().take(200).collect();
        self.frame_digits = self.frame_digits.min(10);
        self.frame_start = self.frame_start.min(1_000_000_000);
        self.seq_fps = if self.seq_fps.is_finite() { self.seq_fps.clamp(1.0, 240.0) } else { 24.0 };
        self.reuse &= !self.build_on;
        if self.reuse_add != "fixed" {
            self.reuse_add = "topup".into();
        }
        self.reuse_new = self.reuse_new.clamp(1, 100_000);
        self.chains = self.chains.clamp(1, 1024);
        self.random = self.random.clamp(1, 100_000);
        self.age = self.age.clamp(1, 100_000);
        self.k = self.k.clamp(1, 1024);
        self.background = self.background.trim().to_string();
        self.seed = self.seed.trim().to_string();
        self.metric = self.metric_kind().name().into();
        if !["free", "fixed", "steps", "toward", "around"].contains(&self.c_angle.as_str()) {
            self.c_angle = "free".into();
        }
        let fin = |v: f64, lo: f64, hi: f64, d: f64| if v.is_finite() { v.clamp(lo, hi) } else { d };
        self.c_angle_deg = fin(self.c_angle_deg, -360.0, 360.0, 0.0);
        self.c_angle_step = fin(self.c_angle_step, 1.0, 180.0, 45.0);
        self.c_x = fin(self.c_x, -100.0, 200.0, 50.0);
        self.c_y = fin(self.c_y, -100.0, 200.0, 50.0);
        self.c_min_size = fin(self.c_min_size, 0.0, 100.0, 0.0);
        self.c_max_size = fin(self.c_max_size, 0.0, 100.0, 0.0);
        self.c_min_ratio = fin(self.c_min_ratio, 0.0, 100.0, 0.0);
        self.c_max_ratio = fin(self.c_max_ratio, 0.0, 100.0, 0.0);
        self.c_grid = self.c_grid.min(256);
        if self.c_area != "detail" {
            self.c_area = "only".into();
        }
        self
    }

    /// The shape rules, without the painted area.
    fn constraints(&self) -> Constraints {
        let (angle, angle_step) = match self.c_angle.as_str() {
            "fixed" => (AngleRule::Fixed, 0.0),
            "steps" => (AngleRule::Free, self.c_angle_step),
            "toward" => (AngleRule::Toward, 0.0),
            "around" => (AngleRule::Around, 0.0),
            _ => (AngleRule::Free, 0.0),
        };
        Constraints {
            angle,
            angle_deg: self.c_angle_deg,
            angle_step,
            point: (self.c_x / 100.0, self.c_y / 100.0),
            min_size: self.c_min_size / 100.0,
            max_size: self.c_max_size / 100.0,
            shrink_over: if self.c_shrink { self.count } else { 0 },
            min_ratio: self.c_min_ratio,
            max_ratio: self.c_max_ratio,
            grid_cells: self.c_grid,
            mask: None,
            detail: None,
        }
    }

    /// Video frames are built in order, each from the one before it
    /// ("build on" or "reuse" mode).
    fn chained(&self) -> bool {
        self.build_on || self.reuse
    }

    /// "Reuse" mode with "fixed": new shapes per frame, at most the shape
    /// count (then no shapes are reused).
    fn reuse_new(&self) -> usize {
        self.reuse_new.min(self.count)
    }

    fn metric_kind(&self) -> Metric {
        Metric::parse(&self.metric).unwrap_or_default()
    }

    fn search(&self) -> SearchConfig {
        SearchConfig {
            chains: self.chains,
            random: self.random,
            age: self.age,
            k: self.k,
            gpu_draw: true,
            gpu_search: true,
            check: false,
            metric: self.metric_kind(),
        }
    }

    /// The settings that change the starting picture or the score and need
    /// "Restart".
    fn restart_key(&self) -> (u32, String, String, String) {
        (self.work_size, self.background.to_lowercase(), self.seed.clone(), self.metric.clone())
    }
}

pub enum Cmd {
    Settings(Settings),
    Play,
    Pause,
    /// "Build on" mode: stop (true) or go on with (false) building frames.
    PauseBuild(bool),
    Restart,
    /// The painted area where shapes may be: `w` x `h` gray values, or
    /// empty for no limit.
    Mask { w: usize, h: usize, gray: Vec<u8> },
    Seek(usize),
    /// Still picture: move the timeline playhead to this shape number.
    ShapeView(usize),
    /// Keyframe a setting at a shape number, with its current value.
    KeySet { field: String, at: usize },
    KeyDelete { field: String, at: usize },
    /// Turns the smooth change between keys of a setting on or off.
    KeySmooth { field: String, on: bool },
    /// Move every key at shape `from` to shape `to`.
    KeyMove { from: usize, to: usize },
    /// Use a mask video, or mask pictures in order, in place of the painted
    /// area. `owned` is deleted after reading (an upload).
    LoadMask { files: Vec<PathBuf>, name: String, owned: Option<PathBuf> },
    /// Swap white and black of the mask file.
    MaskFileInvert(bool),
    /// Go back to the painted area.
    RemoveMaskFile,
    GetMask(oneshot::Sender<Option<MaskData>>),
    /// A small picture of the open file in this shape mode, as a JPEG (see
    /// `try_mode`). The second value is the frame of a video, None = the
    /// one on screen. The answer is None when nothing is open.
    Try(i32, Option<usize>, oneshot::Sender<Option<Vec<u8>>>),
    /// The recipe (settings, keyframes, painted areas), see `recipe.rs`.
    GetRecipe(oneshot::Sender<serde_json::Value>),
    /// Use a recipe, or the settings of an older settings file. On a still
    /// picture, a number builds that many shapes and then pauses (a
    /// snapshot's "Apply settings to workspace").
    Recipe(serde_json::Value, Option<usize>),
    /// Render the video. The folder was picked by the user and checked by
    /// `main.rs` (inside the home folder); None uses the default folder.
    Render(Option<PathBuf>),
    Cancel,
    DismissError,
    /// `origin`: where the file really is, when the user opened it with
    /// the file browser. None for an upload.
    Load { path: PathBuf, name: String, origin: Option<PathBuf> },
    /// What a `.primitive` save file needs, see `SaveData`.
    GetSave(oneshot::Sender<SaveData>),
    /// Opens a `.primitive` save file: loads the source, uses the recipe,
    /// and puts back the shapes of a still picture.
    LoadSave { path: PathBuf, name: String, origin: Option<PathBuf>, recipe: serde_json::Value, shapes: Option<SavedShapes> },
    /// A folder of uploaded pictures, named so that they sort in order.
    LoadSequence { dir: PathBuf, name: String },
    /// One camera frame (a JPEG from the page). The first one starts a
    /// camera build; the next ones swap the target picture and keep
    /// painting on the same canvas. A frame without `start` is dropped
    /// when no camera picture is running, so that a late frame cannot
    /// replace a file loaded after the camera.
    CamFrame { bytes: Vec<u8>, start: bool },
    Export(oneshot::Sender<Result<ExportData, String>>),
    Quit,
}

/// The shapes of a still picture in a save file. `w` x `h` is the working
/// size they were made at; they only fit a picture of that size.
#[derive(Serialize, Deserialize)]
pub struct SavedShapes {
    pub w: i32,
    pub h: i32,
    pub bg: [u8; 4],
    pub shapes: Vec<Shape>,
    pub colors: Vec<[u8; 4]>,
    pub scores: Vec<f64>,
    /// Where the timeline playhead was, None when it followed the build.
    pub head: Option<usize>,
}

/// Everything a `.primitive` save file needs, copied out of the worker.
pub struct SaveData {
    pub recipe: serde_json::Value,
    /// "image", "video", "sequence", or "none".
    pub kind: &'static str,
    pub name: String,
    /// Where the source really is (only known for files opened with the
    /// file browser).
    pub origin: Option<PathBuf>,
    /// The worker's copy of a still picture, to put into the save file.
    pub work_file: Option<PathBuf>,
    pub shapes: Option<SavedShapes>,
}

/// Files that `load` opens as a still picture. Anything else goes to
/// ffmpeg as a video.
pub const STILL_EXT: &[&str] = &["png", "jpg", "jpeg", "bmp", "tif", "tiff", "webp", "tga", "ico", "pnm", "ppm", "qoi"];

/// Everything an image export needs, copied out of the worker.
pub struct ExportData {
    /// File name from the user's pattern, without the extension.
    pub stem: String,
    pub shapes: Vec<Shape>,
    pub colors: Vec<[u8; 4]>,
    pub bg: [u8; 4],
    pub w: i32,
    pub h: i32,
    pub out_size: u32,
    /// The recipe, written into PNG and SVG exports (see `recipe.rs`).
    pub recipe: serde_json::Value,
}

/// The picture to show: a canvas to encode, or a ready JPEG.
pub enum Pic {
    Raw(Pixmap),
    Jpeg(Vec<u8>),
}

/// Hands the newest picture to the encoder thread. Older pictures that were
/// not taken yet are dropped.
#[derive(Default)]
pub struct PicSlot {
    pub pic: Mutex<Option<Pic>>,
    pub ready: Condvar,
}

impl PicSlot {
    fn put(&self, p: Pic) {
        *self.pic.lock().unwrap() = Some(p);
        self.ready.notify_one();
    }
}

pub fn jpeg(rgba: &image::RgbaImage, quality: u8) -> Vec<u8> {
    let rgb: image::RgbImage = image::buffer::ConvertBuffer::convert(rgba);
    let mut out = Vec::new();
    let _ = JpegEncoder::new_with_quality(&mut out, quality).encode_image(&rgb);
    out
}

/// The encoder thread: turns canvases into JPEGs for the pages.
pub fn encoder(slot: Arc<PicSlot>, out: watch::Sender<Arc<Vec<u8>>>) {
    loop {
        let pic = {
            let mut g = slot.pic.lock().unwrap();
            while g.is_none() {
                g = slot.ready.wait(g).unwrap();
            }
            g.take().unwrap()
        };
        let bytes = match pic {
            Pic::Raw(pm) => jpeg(&load::pixmap_to_rgba(&pm), 85),
            Pic::Jpeg(b) => b,
        };
        out.send_replace(Arc::new(bytes));
    }
}

/// Most finished frames that may wait for `FrameSaver`. When they are
/// all waiting, building waits too, so memory use stays small.
const MAX_UNSAVED: usize = 32;

/// Saves the pictures of finished video frames on its own thread. A frame
/// stays in `waiting` until its file is in place, so it can be shown at
/// any moment.
struct FrameSaver {
    shared: Arc<(Mutex<Unsaved>, Condvar)>,
}

#[derive(Default)]
struct Unsaved {
    /// Goes up when the frames are thrown away, so that a picture that is
    /// being saved at that moment is not kept.
    build: u64,
    waiting: BTreeMap<usize, Arc<Pixmap>>,
    error: Option<String>,
}

impl FrameSaver {
    fn new(dir: PathBuf) -> FrameSaver {
        let shared = Arc::new((Mutex::new(Unsaved::default()), Condvar::new()));
        let theirs = shared.clone();
        std::thread::spawn(move || {
            let (lock, changed) = &*theirs;
            let part = dir.join("saving.part");
            loop {
                let (build, i, pic) = {
                    let mut g = lock.lock().unwrap();
                    loop {
                        if let Some((i, p)) = g.waiting.first_key_value() {
                            break (g.build, *i, p.clone());
                        }
                        g = changed.wait(g).unwrap();
                    }
                };
                let bytes = jpeg(&load::pixmap_to_rgba(&pic), 85);
                let written = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&part, bytes));
                let mut g = lock.lock().unwrap();
                if g.build != build {
                    let _ = std::fs::remove_file(&part);
                    continue;
                }
                if let Err(e) = written.and_then(|_| std::fs::rename(&part, dir.join(format!("{i}.jpg")))) {
                    g.error = Some(format!("writing the frame cache: {e}"));
                }
                g.waiting.remove(&i);
                changed.notify_all();
            }
        });
        FrameSaver { shared }
    }

    fn put(&self, i: usize, pic: Pixmap) {
        let (lock, changed) = &*self.shared;
        let mut g = lock.lock().unwrap();
        while g.waiting.len() >= MAX_UNSAVED {
            g = changed.wait(g).unwrap();
        }
        g.waiting.insert(i, Arc::new(pic));
        changed.notify_all();
    }

    /// The picture of frame `i` when it is not in its file yet.
    fn get(&self, i: usize) -> Option<Arc<Pixmap>> {
        self.shared.0.lock().unwrap().waiting.get(&i).cloned()
    }

    fn take_error(&self) -> Option<String> {
        self.shared.0.lock().unwrap().error.take()
    }

    /// Forgets every frame that is not saved yet. Call it before the folder
    /// of saved frames is removed.
    fn clear(&self) {
        let mut g = self.shared.0.lock().unwrap();
        g.build += 1;
        g.waiting.clear();
        g.error = None;
    }
}

/// Saved result of one video frame.
#[derive(Clone, Default)]
struct FrameData {
    shapes: Vec<Shape>,
    colors: Vec<[u8; 4]>,
    scores: Vec<f64>,
    /// `Model::contrast` of the frame's picture, for `Settings::done`.
    contrast: f64,
    /// Time spent adding the frame's shapes.
    time: Duration,
}

struct ImageSrc {
    path: PathBuf,
    name: String,
}

struct VideoSrc {
    /// The uploaded file, kept for its sound. For an image sequence, the
    /// folder that holds the pictures.
    path: PathBuf,
    /// Image sequence: the pictures in order.
    files: Option<Vec<PathBuf>>,
    name: String,
    info: VideoInfo,
    /// Decoded frames at working size, raw RGBA, one after the other.
    raw: PathBuf,
    w: u32,
    h: u32,
    frames: Vec<FrameData>,
    /// Frame loaded in the model.
    cur: usize,
    /// Frame shown (the playhead).
    view: usize,
    /// "Build on" mode: first frame that is not finished.
    frontier: usize,
    /// Playback clock: when play started, and from which frame.
    clock: Option<(Instant, usize)>,
    /// Background of frame 0, used by "build on" mode.
    bg0: [u8; 4],
    /// "Loop video": the second build of every frame. It starts on the
    /// last frame's picture of the first build, so the search picks shapes
    /// for that picture instead of a plain color. Empty until it starts.
    pass2: Vec<FrameData>,
    /// First frame of the second build that is not finished.
    pass2_next: usize,
    /// The last frame's picture of the first build, where the second build
    /// starts.
    end1: Option<(Vec<u8>, Pixmap)>,
}

/// What turns the source into raw frames: ffmpeg for a video, a thread
/// for an image sequence.
enum Decoder {
    Ffmpeg(Child),
    Images { handle: Option<JoinHandle<Result<(), String>>>, stop: Arc<AtomicBool> },
}

impl Decoder {
    fn kill(&mut self) {
        match self {
            Decoder::Ffmpeg(c) => {
                let _ = c.kill();
                let _ = c.wait();
            }
            Decoder::Images { handle, stop } => {
                stop.store(true, Ordering::Relaxed);
                if let Some(h) = handle.take() {
                    let _ = h.join();
                }
            }
        }
    }

    /// None while it runs; then whether it worked.
    fn poll(&mut self) -> Option<Result<(), String>> {
        match self {
            Decoder::Ffmpeg(c) => match c.try_wait() {
                Ok(None) => None,
                Ok(Some(st)) => {
                    let mut err = String::new();
                    if let Some(mut e) = c.stderr.take() {
                        let _ = e.read_to_string(&mut err);
                    }
                    Some(if st.success() { Ok(()) } else { Err(err.trim().to_string()) })
                }
                Err(e) => Some(Err(format!("ffmpeg: {e}"))),
            },
            Decoder::Images { handle, .. } => {
                if !handle.as_ref().is_some_and(|h| h.is_finished()) {
                    return None;
                }
                Some(handle.take().unwrap().join().unwrap_or_else(|_| Err("the picture reader crashed".into())))
            }
        }
    }
}

struct Decode {
    job: Decoder,
    files: Option<Vec<PathBuf>>,
    path: PathBuf,
    name: String,
    info: VideoInfo,
    raw: PathBuf,
    w: u32,
    h: u32,
    expected: f64,
}

/// Where a render goes.
enum Sink {
    Video { child: Child, stdin: ChildStdin, video_only: PathBuf, final_path: PathBuf, container: &'static str },
    Files { dir: PathBuf, fmt: &'static str, writer: FileWriter, naming: Naming },
}

/// Most laps "Loop video" draws before it takes the picture as settled.
const MAX_LOOP_LAPS: u32 = 5;
/// Two pictures are the same for "Loop video" when no color value differs
/// by more than this.
const LOOP_SAME: u8 = 2;

/// "Loop video": the preview frames drawn again on top of the last
/// frame's picture. One lap draws the shapes of every frame in order.
enum LoopState {
    /// Not made yet.
    Idle,
    Running(LoopPass),
    /// The loop frames are in the cache. `laps` is how many laps from the
    /// plain background the picture needs before it stops changing.
    Ready { laps: u32 },
}

struct LoopPass {
    canvas: Pixmap,
    /// The picture at the start of this lap.
    start: Pixmap,
    next: usize,
    laps: u32,
    /// This lap saves its frames to the cache.
    writing: bool,
}

struct RenderJob {
    next: usize,
    /// "Loop video": laps drawn so far without saving frames.
    lap: u32,
    sink: Sink,
    /// "Build on" mode with SVG files: every shape so far.
    acc: Option<(Vec<Shape>, Vec<[u8; 4]>)>,
    /// "Build on" mode: the output canvas, to which each frame adds its own
    /// shapes.
    out: Option<Pixmap>,
    ow: u32,
    oh: u32,
    scale: f64,
    started: Instant,
    first: usize,
}

enum Source {
    None,
    Image(ImageSrc),
    Video(VideoSrc),
}

pub struct Worker {
    rx: Receiver<Cmd>,
    tmp: PathBuf,
    /// The default folder for renders.
    renders: PathBuf,
    /// The folder of the current or last render, shared with the download
    /// routes in `main.rs`.
    render_dir: Arc<Mutex<PathBuf>>,
    settings: Settings,
    /// `restart_key` of the settings the current job was started with.
    applied: (u32, String, String, String),
    /// The painted area where shapes may be: width, height, gray values.
    mask: Option<(usize, usize, Vec<u8>)>,
    mask_file: Option<MaskFile>,
    mask_decode: Option<MaskDecode>,
    mask_file_invert: bool,
    /// The mask file changed after shapes were made: Restart uses it on all.
    mask_stale: bool,
    /// The mask of the frame in the model is all black: no new shapes.
    area_empty: bool,
    /// The seed the current search was started with (shown on the page).
    used_seed: u64,
    source: Source,
    model: Option<Model>,
    playing: bool,
    /// "Build on" mode: when the user paused the building of new frames
    /// (and of a render), the moment they paused. None = building runs.
    build_paused: Option<Instant>,
    /// "Real time" building: the moment the frame that is being built must
    /// be finished. None = set it when the next frame starts to build.
    rt_due: Option<Instant>,
    decode: Option<Decode>,
    render: Option<RenderJob>,
    render_file: Option<String>,
    /// The last render was an image sequence: `render_file` is its folder.
    render_folder: bool,
    /// Full size of the loaded picture or video, for "same as source".
    src_dims: (u32, u32),
    error: Option<String>,
    original_version: u64,
    /// Another number for each loaded file, also one with the same name. It
    /// starts at the clock time, so a restarted program gives new numbers.
    load_id: u64,
    status_tx: Arc<watch::Sender<String>>,
    original_tx: watch::Sender<Arc<Vec<u8>>>,
    pics: Arc<PicSlot>,
    last_publish: Instant,
    /// Time spent adding the shapes of the picture in the model (shown on
    /// the page next to the match).
    build_time: Duration,
    dirty_pic: bool,
    dirty_status: bool,
    /// "Reuse" mode: how many reused shapes the frame being built started
    /// with. None = the first frame, which is built in full.
    reuse_base: Option<usize>,
    /// Last shown "build on" frame from the cache, so it is not sent twice.
    shown_cached: Option<usize>,
    saver: FrameSaver,
    loop_pass: LoopState,
    /// Restart with a new working size: the frame the playhead was on, to
    /// go back to when the video is decoded again.
    restart_view: Option<usize>,
    built_area: Option<BuiltArea>,
    /// Where the loaded file really is, when it came from the file browser.
    origin: Option<PathBuf>,
    /// Still picture: the keyframes of each setting.
    tracks: std::collections::BTreeMap<String, Track>,
    /// The painted areas that keyframes use.
    key_masks: Vec<Option<MaskData>>,
    /// Settings and painted area at the start of the build.
    start_state: (Settings, Option<MaskData>),
    /// Still picture: the shape number the user moved the playhead to.
    /// None = the playhead follows the build.
    shape_view: Option<usize>,
    /// The keyed values now in use. None = apply them again.
    key_sig: Option<serde_json::Value>,
    /// Goes up when a keyframe changes the painted area.
    mask_rev: u64,
    /// The still picture is a live camera feed (see `Cmd::CamFrame`).
    camera: bool,
    /// Still picture: pause the build at this many shapes (see `Cmd::Recipe`).
    stop_at: Option<usize>,
    /// The small model for `try_mode`, kept for the next shape mode.
    /// The text is its score kind.
    try_model: Option<(Model, String)>,
}

fn bg_from(background: &str, target: &[u8]) -> [u8; 4] {
    if background.is_empty() {
        load::average_color(target)
    } else {
        load::parse_hex(background)
    }
}

/// Starts a thread that reads the pictures of an image sequence in order,
/// scales each to `w` x `h` and appends it to `raw` as straight RGBA, the
/// same layout ffmpeg writes for a video.
/// `gray`: write one byte per pixel, brightness times opacity (a mask).
fn read_pictures(files: Vec<PathBuf>, w: u32, h: u32, gray: bool, raw: PathBuf) -> Decoder {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let handle = std::thread::spawn(move || -> Result<(), String> {
        let mut out = std::io::BufWriter::new(File::create(&raw).map_err(|e| e.to_string())?);
        let read = |i: usize, f: &Path| -> Result<Vec<u8>, String> {
            let img = load::open_image(&f.to_string_lossy()).map_err(|_| format!("picture {} of {} is not a picture this program can read", i + 1, files.len()))?;
            let mut rgba = img.to_rgba8();
            if rgba.dimensions() != (w, h) {
                rgba = image::imageops::resize(&rgba, w, h, image::imageops::FilterType::Triangle);
            }
            if !gray {
                return Ok(rgba.into_raw());
            }
            Ok(rgba
                .pixels()
                .map(|p| {
                    let [r, g, b, a] = p.0.map(|v| v as u32);
                    ((r * 299 + g * 587 + b * 114) / 1000 * a / 255) as u8
                })
                .collect())
        };
        // Several pictures at a time, written in order.
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(8);
        for (k, group) in files.chunks(threads).enumerate() {
            if flag.load(Ordering::Relaxed) {
                return Err("stopped".into());
            }
            let done: Vec<Result<Vec<u8>, String>> = std::thread::scope(|s| {
                let read = &read;
                let jobs: Vec<_> = group.iter().enumerate().map(|(j, f)| s.spawn(move || read(k * threads + j, f))).collect();
                jobs.into_iter().map(|j| j.join().unwrap_or_else(|_| Err("the picture reader crashed".into()))).collect()
            });
            for px in done {
                out.write_all(&px?).map_err(|e| e.to_string())?;
            }
        }
        out.flush().map_err(|e| e.to_string())
    });
    Decoder::Images { handle: Some(handle), stop }
}

/// Sets the frame that is loaded in the model.
fn v_cur(source: &mut Source, i: usize) {
    if let Source::Video(v) = source {
        v.cur = i;
    }
}

/// Removes a file, or a whole folder (an uploaded image sequence).
fn remove_path(p: &Path) {
    if p.is_dir() {
        let _ = std::fs::remove_dir_all(p);
    } else {
        let _ = std::fs::remove_file(p);
    }
}

/// A random seed from the clock, kept to 9 digits so it is easy to read
/// and type back in.
fn now_seed() -> u64 {
    let n = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
    n % 999_999_999 + 1
}

impl Worker {
    pub fn new(
        rx: Receiver<Cmd>,
        tmp: PathBuf,
        renders: PathBuf,
        render_dir: Arc<Mutex<PathBuf>>,
        status_tx: Arc<watch::Sender<String>>,
        original_tx: watch::Sender<Arc<Vec<u8>>>,
        pics: Arc<PicSlot>,
    ) -> Worker {
        let settings = Settings::default();
        let saver = FrameSaver::new(tmp.join("built"));
        Worker {
            rx,
            tmp,
            renders,
            render_dir,
            applied: settings.restart_key(),
            mask: None,
            mask_file: None,
            mask_decode: None,
            mask_file_invert: false,
            mask_stale: false,
            area_empty: false,
            used_seed: 0,
            settings,
            source: Source::None,
            model: None,
            playing: false,
            build_paused: None,
            rt_due: None,
            decode: None,
            render: None,
            render_file: None,
            render_folder: false,
            src_dims: (0, 0),
            error: None,
            original_version: 0,
            load_id: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64),
            status_tx,
            original_tx,
            pics,
            last_publish: Instant::now(),
            build_time: Duration::ZERO,
            dirty_pic: false,
            dirty_status: true,
            shown_cached: None,
            saver,
            reuse_base: None,
            loop_pass: LoopState::Idle,
            restart_view: None,
            built_area: None,
            tracks: Default::default(),
            key_masks: Vec::new(),
            start_state: (Settings::default(), None),
            shape_view: None,
            origin: None,
            key_sig: None,
            mask_rev: 0,
            camera: false,
            stop_at: None,
            try_model: None,
        }
    }

    fn fail(&mut self, msg: impl Into<String>) {
        let m = msg.into();
        eprintln!("error: {m}");
        self.error = Some(m);
        self.dirty_status = true;
    }

    /// Runs until `Quit` or until the server goes away.
    pub fn run(&mut self) {
        loop {
            // A picture or status that is waiting for its turn must not wait
            // for the idle time as well.
            let due = PUBLISH_EVERY.saturating_sub(self.last_publish.elapsed());
            let wait = self.idle_wait().map(|d| if self.dirty_pic || self.dirty_status { d.min(due) } else { d });
            // Look often whether the masks are read.
            let wait = if self.mask_decode.is_some() { wait.map(|d| d.min(Duration::from_millis(100))) } else { wait };
            let first = match wait {
                None => self.rx.try_recv().ok(),
                Some(d) => match self.rx.recv_timeout(d) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return self.shutdown(),
                },
            };
            let mut cmds: Vec<Cmd> = first.into_iter().collect();
            cmds.extend(self.rx.try_iter());
            let mut cmds = cmds.into_iter().peekable();
            while let Some(c) = cmds.next() {
                if matches!(c, Cmd::Quit) {
                    return self.shutdown();
                }
                // A timeline drag: only the newest position matters.
                if matches!(c, Cmd::ShapeView(_)) && matches!(cmds.peek(), Some(Cmd::ShapeView(_))) {
                    continue;
                }
                // Camera: only the newest frame matters.
                if matches!(c, Cmd::CamFrame { .. }) && matches!(cmds.peek(), Some(Cmd::CamFrame { .. })) {
                    continue;
                }
                self.command(c);
            }
            self.tick();
            self.publish(false);
        }
    }

    fn shutdown(&mut self) {
        if let Some(mut d) = self.decode.take() {
            d.job.kill();
        }
        self.remove_mask_file();
        self.saver.clear();
        self.cancel_render();
    }

    // ---------------------------------------------------------------- state

    fn video(&self) -> Option<&VideoSrc> {
        match &self.source {
            Source::Video(v) => Some(v),
            _ => None,
        }
    }

    fn shape_count(&self) -> usize {
        self.model.as_ref().map_or(0, |m| m.shapes.len())
    }

    /// True when frame building is paused. Only "build on" mode can pause.
    fn building_paused(&self) -> bool {
        self.build_paused.is_some() && self.settings.chained() && self.video().is_some()
    }

    /// "Real time" building is on for this source.
    fn realtime(&self) -> bool {
        self.settings.realtime && self.settings.build_on && self.video().is_some()
    }

    /// "Loop video" is on for this source.
    fn looping(&self) -> bool {
        self.settings.loop_video && self.settings.build_on && self.video().is_some_and(|v| !v.frames.is_empty())
    }

    /// "Loop video": every frame of the first build is done and the second
    /// build is not finished.
    fn pass2_building(&self) -> bool {
        self.looping() && self.video().is_some_and(|v| v.frontier >= v.frames.len() && v.pass2_next < v.frames.len())
    }

    /// "Loop video": how many laps a render draws without saving before the
    /// lap it saves. The first is the first build, the rest are the second
    /// build drawn again. None = the loop frames are not made yet.
    fn render_laps(&self) -> Option<u32> {
        match self.loop_pass {
            LoopState::Ready { laps } => Some(laps + 1),
            _ => None,
        }
    }

    /// "Loop video": every frame is built and the loop frames are not
    /// made yet.
    fn loop_pending(&self) -> bool {
        self.looping()
            && self.video().is_some_and(|v| v.frontier >= v.frames.len())
            && !matches!(self.loop_pass, LoopState::Ready { .. })
    }

    /// "Loop video": a short piece of the redraw of the second build. It
    /// starts on the second build's last picture. Laps without saving run
    /// until a lap ends on the picture it started from. Then one more lap
    /// saves every frame to the cache.
    fn loop_step(&mut self) {
        let (Some(m), Source::Video(v)) = (&self.model, &self.source) else { return };
        let n = v.frames.len();
        if !matches!(self.loop_pass, LoopState::Running(_)) {
            let pass = LoopPass { canvas: m.canvas.clone(), start: m.canvas.clone(), next: 0, laps: 1, writing: false };
            self.loop_pass = LoopState::Running(pass);
            self.dirty_status = true;
        }
        let LoopState::Running(p) = &mut self.loop_pass else { return };
        let dir = self.tmp.join("built");
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_millis(30) {
            if p.next < n {
                let fd = &v.pass2[p.next];
                model::draw_shapes(&mut p.canvas, &fd.shapes, &fd.colors, m.scale);
                if p.writing {
                    let bytes = jpeg(&load::pixmap_to_rgba(&p.canvas), 85);
                    if let Err(e) = std::fs::write(dir.join(format!("loop-{}.jpg", p.next)), bytes) {
                        self.loop_pass = LoopState::Idle;
                        self.settings.loop_video = false;
                        return self.fail(format!("writing the frame cache: {e}"));
                    }
                }
                p.next += 1;
            } else if p.writing {
                self.loop_pass = LoopState::Ready { laps: p.laps };
                self.shown_cached = None;
                self.dirty_pic = true;
                self.dirty_status = true;
                return;
            } else {
                let same = p.canvas.data().iter().zip(p.start.data()).all(|(a, b)| a.abs_diff(*b) <= LOOP_SAME);
                if same || p.laps >= MAX_LOOP_LAPS {
                    p.writing = true;
                } else {
                    p.laps += 1;
                    p.start = p.canvas.clone();
                }
                p.next = 0;
            }
        }
    }

    /// "Real time" building: the frame has all its shapes before its time
    /// is up. How long the loop must wait until the frame's time is up.
    fn rt_wait(&self) -> Option<Duration> {
        if !self.realtime() || !self.full() {
            return None;
        }
        let v = self.video()?;
        let n = v.frames.len();
        let building = (v.frontier < n && self.render.as_ref().is_none_or(|r| r.next >= v.frontier))
            || (self.pass2_building() && self.render.as_ref().is_none_or(|r| r.next >= n));
        if !building {
            return None;
        }
        self.rt_due.map(|d| d.saturating_duration_since(Instant::now()))
    }

    /// "Build on" mode: one piece of work on the first unfinished frame.
    /// Normally a frame is finished when it is full. In "real time" the
    /// clock decides: the frame gets shapes until its time is up, and a
    /// frame that is full early waits for the clock.
    fn build_frontier(&mut self) {
        if self.pass2_building() && self.video().is_some_and(|v| v.pass2.is_empty()) {
            self.start_pass2();
        }
        if self.realtime() {
            let fps = self.video().map_or(24.0, |v| v.info.fps).max(0.1);
            let frame = Duration::from_secs_f64(1.0 / fps);
            let now = Instant::now();
            let due = *self.rt_due.get_or_insert(now + frame);
            if now >= due {
                // A step that ran over takes its extra time from the next frame.
                self.rt_due = Some((due + frame).max(now));
                self.finish_frontier();
            } else if !self.full() {
                self.step();
            }
        } else if !self.full() {
            self.step();
        } else {
            self.finish_frontier();
        }
    }

    /// `Settings::done` for the picture that is being worked on now.
    /// In "reuse" mode with a fixed number, the first frame is full at the
    /// shape count and a later frame when it has that many new shapes.
    fn full(&self) -> bool {
        let Some(m) = &self.model else { return false };
        if self.area_empty {
            return true;
        }
        let s = &self.settings;
        // "Stop at match" is not used here: the first frame gets the full
        // shape count, the later ones their number of new shapes.
        if s.reuse && s.reuse_add == "fixed" && self.video().is_some() {
            return m.shapes.len() >= self.reuse_base.map_or(s.count, |base| base + s.reuse_new());
        }
        s.done(m.shapes.len(), Some(m.score), m.contrast)
    }

    /// True when there is search work that "Restart" or a mode flip would
    /// throw away.
    fn has_work(&self) -> bool {
        match &self.source {
            Source::Video(v) => self.shape_count() > 0 || v.frames.iter().any(|f| !f.shapes.is_empty()),
            Source::Image(_) => self.shape_count() > 0,
            Source::None => false,
        }
    }

    /// How long the loop may wait for a command. None = there is work to
    /// do now.
    fn idle_wait(&self) -> Option<Duration> {
        if self.decode.is_some() {
            return Some(Duration::from_millis(100));
        }
        if self.render.is_some() {
            if self.building_paused() {
                return Some(Duration::from_millis(100));
            }
            return self.rt_wait();
        }
        if self.model.is_none() {
            return Some(Duration::from_secs(1));
        }
        let full = self.full();
        match &self.source {
            Source::Image(_) => (self.playing && !full).then_some(()).map_or(Some(Duration::from_secs(1)), |_| None),
            Source::Video(v) => {
                if self.pass2_building() {
                    if !self.building_paused() {
                        return self.rt_wait();
                    }
                } else if self.loop_pending() {
                    return None;
                }
                if self.settings.chained() && v.frontier < v.frames.len() && !self.building_paused() {
                    return self.rt_wait();
                }
                if !full && !self.settings.chained() {
                    return None;
                }
                if self.playing {
                    let fps = v.info.fps;
                    let (t0, f0) = v.clock.unwrap_or((Instant::now(), v.view));
                    let shown = v.view.max(f0);
                    let next_due = t0 + Duration::from_secs_f64((shown + 1 - f0) as f64 / fps);
                    Some(next_due.saturating_duration_since(Instant::now()).min(Duration::from_millis(100)))
                } else {
                    Some(Duration::from_secs(1))
                }
            }
            Source::None => Some(Duration::from_secs(1)),
        }
    }

    // ------------------------------------------------------------- commands

    fn command(&mut self, c: Cmd) {
        self.dirty_status = true;
        match c {
            Cmd::Settings(s) => {
                if self.render.is_some() {
                    return;
                }
                self.apply_settings(s.clamped());
            }
            Cmd::Play => {
                self.stop_at = None;
                if self.render.is_some() {
                    return;
                }
                if self.shape_view.take().is_some() {
                    self.dirty_pic = true;
                    self.key_sig = None;
                    self.sync_keys();
                }
                if let Source::Image(_) = self.source {
                    if self.full() {
                        return;
                    }
                }
                self.playing = true;
                if let Source::Video(v) = &mut self.source {
                    v.clock = Some((Instant::now(), v.view));
                }
            }
            Cmd::Pause => {
                self.stop_at = None;
                self.playing = false;
                if let Source::Video(v) = &mut self.source {
                    v.clock = None;
                }
            }
            Cmd::PauseBuild(pause) => {
                match (pause, self.build_paused) {
                    (true, None) => self.build_paused = Some(Instant::now()),
                    (false, Some(t)) => {
                        // Leave the paused time out of the render's time left.
                        if let Some(r) = &mut self.render {
                            r.started += t.elapsed();
                        }
                        self.build_paused = None;
                        self.rt_due = None;
                    }
                    _ => {}
                }
            }
            Cmd::Restart => {
                self.stop_at = None;
                if self.render.is_none() {
                    self.restart();
                }
            }
            Cmd::Mask { w, h, gray } => {
                if self.render.is_some() {
                    return;
                }
                self.mask = (w > 0 && h > 0 && gray.len() == w * h).then_some((w, h, gray));
                self.push_constraints();
            }
            Cmd::Seek(f) => {
                if self.render.is_none() {
                    self.seek(f);
                }
            }
            Cmd::Render(dir) => self.start_render(dir),
            Cmd::Cancel => self.cancel_render(),
            Cmd::DismissError => self.error = None,
            Cmd::Load { path, name, origin } => {
                if self.render.is_some() {
                    self.fail("A render is running. Cancel it before loading a new file.");
                    let _ = std::fs::remove_file(&path);
                    return;
                }
                self.load(path, name);
                self.origin = origin;
            }
            Cmd::CamFrame { bytes, start } => self.camera_frame(bytes, start),
            Cmd::GetSave(reply) => {
                let _ = reply.send(self.save_data());
            }
            Cmd::LoadSave { path, name, origin, recipe, shapes } => {
                if self.render.is_some() {
                    self.fail("A render is running. Cancel it before opening a save file.");
                    let _ = std::fs::remove_file(&path);
                    return;
                }
                self.load_save(path, name, origin, recipe, shapes);
            }
            Cmd::LoadSequence { dir, name } => {
                if self.render.is_some() {
                    self.fail("A render is running. Cancel it before loading a new file.");
                    let _ = std::fs::remove_dir_all(&dir);
                    return;
                }
                self.load_sequence(dir, name);
            }
            Cmd::Export(reply) => {
                let _ = reply.send(self.export_data());
            }
            Cmd::ShapeView(n) => {
                if self.render.is_none() {
                    self.view_shape(n);
                }
            }
            Cmd::KeySet { field, at } => {
                if self.render.is_none() {
                    self.key_set(field, at);
                }
            }
            Cmd::KeyDelete { field, at } => {
                if self.render.is_none() {
                    self.key_delete(&field, at);
                }
            }
            Cmd::KeySmooth { field, on } => {
                if self.render.is_none() {
                    self.key_smooth(&field, on);
                }
            }
            Cmd::KeyMove { from, to } => {
                if self.render.is_none() {
                    self.key_move(from, to);
                }
            }
            Cmd::LoadMask { files, name, owned } => {
                if self.render.is_some() {
                    if let Some(p) = owned {
                        remove_path(&p);
                    }
                    return self.fail("A render is running. Load the mask when it is done.");
                }
                self.load_mask(files, name, owned);
            }
            Cmd::MaskFileInvert(on) => {
                if self.render.is_none() && self.mask_file_invert != on {
                    self.mask_file_invert = on;
                    self.mask_file_changed();
                }
            }
            Cmd::RemoveMaskFile => {
                if self.render.is_none() {
                    self.remove_mask_file();
                    self.mask_file_changed();
                }
            }
            Cmd::GetMask(reply) => {
                let _ = reply.send(self.mask.clone());
            }
            Cmd::Try(mode, frame, reply) => {
                // The page closed the strip: the answer is not wanted any more.
                if !reply.is_closed() {
                    let pic = if self.render.is_none() { self.try_mode(mode, frame) } else { None };
                    let _ = reply.send(pic);
                }
            }
            Cmd::GetRecipe(reply) => {
                let _ = reply.send(self.recipe());
            }
            Cmd::Recipe(r, play_to) => {
                if self.render.is_some() {
                    self.fail("A render is running. Cancel it before loading a recipe.");
                    return;
                }
                self.apply_recipe(r);
                if let (Some(n), Source::Image(_), true) = (play_to, &self.source, self.model.is_some()) {
                    self.stop_at = Some(n.min(self.settings.count));
                    self.playing = !self.full() && n > 0;
                    self.dirty_status = true;
                }
            }
            Cmd::Quit => {}
        }
    }

    // ------------------------------------------------------------ keyframes

    /// The value of every keyed setting when `n` shapes are on the picture.
    fn keyed_values(&self, n: usize) -> serde_json::Map<String, serde_json::Value> {
        self.tracks.iter().map(|(f, t)| (f.clone(), t.value_at(f, n))).collect()
    }

    /// Shows values of keyed settings on the page. The search does not use
    /// them until `use_values`.
    fn set_values(&mut self, values: serde_json::Map<String, serde_json::Value>) {
        if let Ok(serde_json::Value::Object(mut s)) = serde_json::to_value(&self.settings) {
            for (f, v) in values.iter().filter(|(f, _)| *f != MASK_KEY) {
                s.insert(f.clone(), v.clone());
            }
            if let Ok(new) = serde_json::from_value::<Settings>(serde_json::Value::Object(s)) {
                self.settings = new.clamped();
            }
        }
        if let Some(id) = values.get(MASK_KEY).and_then(|v| v.as_u64()) {
            let mask = self.key_masks.get(id as usize).cloned().flatten();
            if mask != self.mask {
                self.mask = mask;
                self.mask_rev += 1;
            }
        }
        self.dirty_status = true;
    }

    /// Puts values of keyed settings into use.
    fn use_values(&mut self, values: serde_json::Map<String, serde_json::Value>) {
        self.set_values(values);
        if let Some(m) = &mut self.model {
            m.set_search(self.settings.search());
        }
        self.push_constraints();
    }

    /// Before a shape is added: use the keyed values for this shape number.
    fn sync_keys(&mut self) {
        if !matches!(self.source, Source::Image(_)) {
            return;
        }
        let values = self.keyed_values(self.shape_count());
        let sig = serde_json::Value::Object(values.clone());
        if self.key_sig.as_ref() != Some(&sig) {
            self.use_values(values);
            self.key_sig = Some(sig);
        }
    }

    fn view_shape(&mut self, n: usize) {
        if !matches!(self.source, Source::Image(_)) || self.model.is_none() {
            return;
        }
        let n = n.min(self.settings.count);
        self.playing = false;
        self.stop_at = None;
        self.shape_view = Some(n);
        self.set_values(self.keyed_values(n));
        self.key_sig = None;
        self.dirty_pic = true;
    }

    /// A place in `key_masks` for this painted area.
    fn mask_id(&mut self, mask: Option<MaskData>) -> usize {
        if let Some(i) = self.key_masks.iter().position(|m| *m == mask) {
            return i;
        }
        self.key_masks.push(mask);
        self.key_masks.len() - 1
    }

    /// Shapes after a changed key were made for the old settings, so they
    /// go. The shapes before it stay. The playhead stays where it is, and
    /// the build goes on from there when the user presses Play.
    fn rebuild_from(&mut self, n: usize) {
        self.key_sig = None;
        let playing = self.playing;
        let Some(m) = &mut self.model else { return };
        let len = m.shapes.len();
        if n < len {
            m.truncate(n);
            if !playing && self.shape_view.is_none() {
                self.shape_view = Some(len);
            }
            self.dirty_pic = true;
        }
    }

    /// The page shows the values at the playhead after keys changed.
    fn show_head_values(&mut self) {
        let head = self.shape_view.unwrap_or(self.shape_count());
        self.set_values(self.keyed_values(head));
    }

    fn key_set(&mut self, field: String, at: usize) {
        if !KEYABLE.contains(&field.as_str()) || !matches!(self.source, Source::Image(_)) {
            return;
        }
        let at = at.min(self.settings.count.saturating_sub(1));
        let (value, start) = if field == MASK_KEY {
            let (now, first) = (self.mask.clone(), self.start_state.1.clone());
            (json!(self.mask_id(now)), json!(self.mask_id(first)))
        } else {
            let value_of = |s: &Settings| serde_json::to_value(s).map(|v| v[field.as_str()].clone()).unwrap_or_default();
            (value_of(&self.settings), value_of(&self.start_state.0))
        };
        let from = self.tracks.get(&field).map_or(at, |t| t.affected_from(&field, at));
        let track = self.tracks.entry(field).or_insert_with(|| Track { start, keys: Default::default(), smooth: true });
        if track.keys.get(&at) != Some(&value) {
            track.keys.insert(at, value);
            self.rebuild_from(from);
        }
    }

    fn key_delete(&mut self, field: &str, at: usize) {
        let Some(track) = self.tracks.get_mut(field) else { return };
        let from = track.affected_from(field, at);
        if track.keys.remove(&at).is_none() {
            return;
        }
        // The last key of a setting is gone: back to the starting value.
        if track.keys.is_empty() {
            let start = track.start.clone();
            self.tracks.remove(field);
            self.use_values(std::iter::once((field.to_string(), start)).collect());
        }
        self.rebuild_from(from);
        self.show_head_values();
    }

    fn key_smooth(&mut self, field: &str, on: bool) {
        let Some(track) = self.tracks.get_mut(field) else { return };
        if track.smooth == on || !BLENDED.contains(&field) {
            return;
        }
        track.smooth = on;
        let first = track.keys.keys().next().copied().unwrap_or(0);
        self.rebuild_from(first);
        self.show_head_values();
    }

    fn key_move(&mut self, from: usize, to: usize) {
        let to = to.min(self.settings.count.saturating_sub(1));
        if from == to {
            return;
        }
        let mut first = None;
        for (f, t) in self.tracks.iter_mut() {
            let affected = t.affected_from(f, from).min(t.affected_from(f, to));
            if let Some(v) = t.keys.remove(&from) {
                t.keys.insert(to, v);
                first = Some(first.map_or(affected, |n: usize| n.min(affected)));
            }
        }
        if let Some(n) = first {
            self.rebuild_from(n);
            self.show_head_values();
        }
    }

    // --------------------------------------------------------------- recipe

    /// The recipe of the current work. Keyed settings and the painted area
    /// hold their values from before the first keyframe.
    fn recipe(&self) -> serde_json::Value {
        let mut settings = serde_json::to_value(&self.settings).unwrap_or_default();
        if let Some(s) = settings.as_object_mut() {
            // Worked out by the program from `out_preset` and the source.
            s.remove("out_size");
        }
        let area_text = |id: &serde_json::Value| {
            let area = id.as_u64().and_then(|i| self.key_masks.get(i as usize)).cloned().flatten();
            area.as_ref().and_then(recipe::area_to_text).map_or(serde_json::Value::Null, serde_json::Value::String)
        };
        let mut area = self.mask.as_ref().and_then(recipe::area_to_text);
        let mut keys = serde_json::Map::new();
        for (field, t) in &self.tracks {
            let list: Vec<serde_json::Value> = if field == MASK_KEY {
                area = area_text(&t.start).as_str().map(str::to_string);
                t.keys.iter().map(|(at, v)| json!([at, area_text(v)])).collect()
            } else {
                settings[field.as_str()] = t.start.clone();
                t.keys.iter().map(|(at, v)| json!([at, v])).collect()
            };
            keys.insert(field.clone(), json!({ "smooth": t.smooth, "keys": list }));
        }
        json!({ "app": "primitive-gui", "recipe": recipe::VERSION, "settings": settings, "area": area, "keys": keys })
    }

    /// `value` as the setting `field`, when it fits that setting.
    fn setting_value(&self, field: &str, value: &serde_json::Value) -> Option<serde_json::Value> {
        let mut s = serde_json::to_value(&self.settings).ok()?;
        let slot = s.as_object_mut()?.get_mut(field)?;
        *slot = value.clone();
        serde_json::from_value::<Settings>(s).ok()?;
        Some(value.clone())
    }

    /// Uses a recipe. A setting that is missing or does not fit keeps its
    /// value, so files from older and newer versions still load. A recipe
    /// replaces the painted area and all keyframes, and a still picture
    /// starts again (the build waits for Play). An older settings file
    /// (no "recipe" number) changes only the settings.
    fn apply_recipe(&mut self, r: serde_json::Value) {
        let mut next = serde_json::to_value(&self.settings).unwrap_or_default();
        if let Some(given) = r["settings"].as_object() {
            for (k, v) in given.iter().filter(|(k, _)| *k != "out_size") {
                if let Some(v) = self.setting_value(k, v) {
                    next[k.as_str()] = v;
                }
            }
        }
        if let Ok(s) = serde_json::from_value::<Settings>(next) {
            self.apply_settings(s.clamped());
        }
        if r["recipe"].as_u64().is_none() {
            return;
        }
        let dims = self.model.as_ref().map(|m| (m.w as u32, m.h as u32));
        let fit = |a: Option<MaskData>| a.map(|a| dims.map_or(a.clone(), |(w, h)| recipe::fit_area(a, w, h)));
        self.mask = fit(recipe::area_from_text(&r["area"]));
        self.mask_rev += 1;
        self.tracks.clear();
        self.key_masks.clear();
        self.shape_view = None;
        self.key_sig = None;
        if matches!(self.source, Source::Image(_)) {
            let last = self.settings.count.saturating_sub(1);
            for (field, t) in r["keys"].as_object().into_iter().flatten() {
                if !KEYABLE.contains(&field.as_str()) {
                    continue;
                }
                let mut keys = std::collections::BTreeMap::new();
                for pair in t["keys"].as_array().into_iter().flatten() {
                    let (Some(at), v) = (pair[0].as_u64(), &pair[1]) else { continue };
                    let value = if field == MASK_KEY {
                        let area = fit(recipe::area_from_text(v));
                        Some(json!(self.mask_id(area)))
                    } else {
                        self.setting_value(field, v)
                    };
                    if let Some(value) = value {
                        keys.insert((at as usize).min(last), value);
                    }
                }
                if keys.is_empty() {
                    continue;
                }
                let start = if field == MASK_KEY {
                    json!(self.mask_id(self.mask.clone()))
                } else {
                    serde_json::to_value(&self.settings).map(|s| s[field.as_str()].clone()).unwrap_or_default()
                };
                let smooth = t["smooth"].as_bool().unwrap_or(true);
                self.tracks.insert(field.clone(), Track { start, keys, smooth });
            }
        }
        self.start_state = (self.settings.clone(), self.mask.clone());
        self.push_constraints();
        if self.model.is_some() && matches!(self.source, Source::Image(_)) {
            self.restart();
            self.playing = false;
        } else {
            self.sync_keys();
        }
    }

    fn apply_settings(&mut self, s: Settings) {
        let old = std::mem::replace(&mut self.settings, s);
        self.settings.out_size = old.out_size;
        self.resolve_out();
        self.fix_format();
        let new = self.settings.clone();
        // A new frame rate for an image sequence changes playback and renders.
        if new.seq_fps != old.seq_fps {
            let fps = new.seq_fps;
            if let Source::Video(v) = &mut self.source {
                if v.files.is_some() {
                    v.info.fps = fps;
                    v.info.fps_text = format!("{fps}");
                    v.info.duration = v.frames.len() as f64 / fps;
                    if v.clock.is_some() {
                        v.clock = Some((Instant::now(), v.view));
                    }
                }
            }
        }
        if let Some(m) = &mut self.model {
            m.set_search(new.search());
        }
        self.push_constraints();
        if old.realtime != new.realtime {
            self.rt_due = None;
        }
        if old.loop_video != new.loop_video {
            self.shown_cached = None;
            self.dirty_pic = true;
        }
        // A change of video mode ("fresh", "build on" or "reuse") clears
        // every frame.
        if (old.build_on, old.reuse) != (new.build_on, new.reuse) && self.video().is_some() {
            self.reset_video_frames();
        }
        // A higher shape count or another stop setting lets a finished
        // image go on.
        let loosened = new.count > old.count || new.stop_match != old.stop_match || new.stop_floor != old.stop_floor || new.min_count > old.min_count;
        if loosened && matches!(self.source, Source::Image(_)) && !self.full() {
            let was_full = self.model.as_ref().is_some_and(|m| old.done(m.shapes.len(), Some(m.score), m.contrast));
            if was_full {
                self.playing = true;
            }
        }
        // A lower shape count cuts the current picture.
        if new.count < old.count && !(self.settings.chained() && self.video().is_some()) {
            let n = self.settings.count;
            if let Some(m) = &mut self.model {
                if m.shapes.len() > n {
                    m.truncate(n);
                    self.dirty_pic = true;
                }
            }
        }
    }

    /// Works out the output long side from the size choice and the size of
    /// the loaded file. The picture keeps its shape and fits inside the box.
    /// The presets turn the box upright for an upright picture.
    fn resolve_out(&mut self) {
        let (sw, sh) = self.src_dims;
        if sw == 0 || sh == 0 {
            return;
        }
        let s = &self.settings;
        let (bw, bh) = match s.out_preset.as_str() {
            "custom" => (s.out_w, s.out_h),
            "source" => (sw, sh),
            p => {
                let short: u32 = p.parse().unwrap_or(1080);
                let long = short * 16 / 9;
                if sw >= sh {
                    (long, short)
                } else {
                    (short, long)
                }
            }
        };
        let scale = (bw as f64 / sw as f64).min(bh as f64 / sh as f64);
        self.settings.out_size = ((sw.max(sh) as f64 * scale).round() as u32).clamp(16, 16384);
    }

    /// Picks a format that fits the loaded file when the current one does not.
    fn fix_format(&mut self) {
        let list = if self.video().is_some() { export::VIDEO_FORMATS } else { export::IMAGE_FORMATS };
        if !list.contains(&self.settings.export_fmt.as_str()) {
            self.settings.export_fmt = list[0].to_string();
        }
    }

    fn source_name(&self) -> &str {
        match &self.source {
            Source::Image(i) => &i.name,
            Source::Video(v) => &v.name,
            Source::None => "",
        }
    }

    fn naming(&self) -> Naming {
        let s = &self.settings;
        let shapes = if self.video().is_some() { s.count } else { self.shape_count() };
        Naming::new(&s.name_pattern, s.frame_digits, s.frame_start, self.source_name(), shapes, s.mode)
    }

    /// Example file name for the page, for the chosen format.
    fn name_example(&self) -> String {
        if matches!(self.source, Source::None) {
            return String::new();
        }
        let n = self.naming();
        let fmt = self.settings.export_fmt.as_str();
        match fmt.strip_suffix("-seq") {
            Some(ext) => format!("{}/{}.{ext}", n.single(), n.frame(0)),
            None => format!("{}.{fmt}", n.single()),
        }
    }

    fn seek(&mut self, f: usize) {
        let build_on = self.settings.chained();
        let Source::Video(v) = &mut self.source else { return };
        let n = v.frames.len();
        let mut f = f.min(n.saturating_sub(1));
        if build_on {
            f = f.min(v.frontier.min(n - 1));
        }
        v.view = f;
        if self.playing {
            v.clock = Some((Instant::now(), f));
        }
        if !build_on {
            self.switch_to(f);
        }
        self.dirty_pic = true;
    }

    // ----------------------------------------------------------- loading

    fn clear_source(&mut self) {
        self.load_id += 1;
        if let Some(mut d) = self.decode.take() {
            d.job.kill();
            let _ = std::fs::remove_file(&d.raw);
            remove_path(&d.path);
        }
        self.remove_mask_file();
        match std::mem::replace(&mut self.source, Source::None) {
            Source::Image(i) => {
                let _ = std::fs::remove_file(&i.path);
            }
            Source::Video(v) => {
                remove_path(&v.path);
                let _ = std::fs::remove_file(&v.raw);
            }
            Source::None => {}
        }
        self.saver.clear();
        let _ = std::fs::remove_dir_all(self.tmp.join("built"));
        self.try_model = None;
        self.model = None;
        self.playing = false;
        self.build_paused = None;
        self.rt_due = None;
        self.shown_cached = None;
        self.loop_pass = LoopState::Idle;
        self.tracks.clear();
        self.key_masks.clear();
        self.shape_view = None;
        self.key_sig = None;
        self.origin = None;
        self.camera = false;
    }

    /// A camera frame. The first frame (or one of another size) starts a
    /// still-picture build from it. After that each frame becomes the new
    /// target and the shapes go on top of the canvas so far, like "build
    /// on" video mode. The shape list starts empty for each frame.
    fn camera_frame(&mut self, bytes: Vec<u8>, start: bool) {
        if self.render.is_some() || (!self.camera && !start) {
            return;
        }
        let img = match image::load_from_memory(&bytes) {
            Ok(i) => i,
            Err(_) => return,
        };
        if self.camera && self.model.is_some() {
            let small = load::shrink(img, self.settings.work_size);
            let (target, w, h) = load::premultiplied(&small);
            let m = self.model.as_mut().unwrap();
            if (w, h) == (m.w, m.h) {
                let start = (m.current().to_vec(), m.canvas.clone());
                let bg = m.bg;
                m.set_target(target, bg, Some(start));
                self.shape_view = None;
                self.dirty_pic = true;
                self.publish_original();
                return;
            }
        }
        // Removes the old source (and an old camera frame) first. A camera
        // frame of another size is still the same camera.
        let (same, id) = (self.camera, self.load_id);
        self.clear_source();
        if same {
            self.load_id = id;
        }
        let path = self.tmp.join("camera.jpg");
        if let Err(e) = std::fs::write(&path, &bytes) {
            return self.fail(format!("saving the camera frame: {e}"));
        }
        self.error = None;
        self.render_file = None;
        self.source = Source::Image(ImageSrc { path, name: "camera".into() });
        self.start_image(true);
        self.camera = true;
    }

    // ----------------------------------------------------------- save files

    fn save_data(&self) -> SaveData {
        let (kind, name, work_file) = match (&self.source, &self.decode) {
            (Source::Image(i), _) => ("image", i.name.clone(), Some(i.path.clone())),
            (Source::Video(v), _) => (if v.files.is_some() { "sequence" } else { "video" }, v.name.clone(), None),
            (Source::None, Some(d)) => (if d.files.is_some() { "sequence" } else { "video" }, d.name.clone(), None),
            (Source::None, None) => ("none", String::new(), None),
        };
        let shapes = match (&self.source, &self.model) {
            // Camera: the shapes are only those of the last frame, painted
            // over the older frames, so they would not give the picture
            // back. The save keeps the recipe and the first frame.
            (Source::Image(_), Some(_)) if self.camera => None,
            (Source::Image(_), Some(m)) => Some(SavedShapes {
                w: m.w,
                h: m.h,
                bg: m.bg,
                shapes: m.shapes.clone(),
                colors: m.colors.clone(),
                scores: m.scores.clone(),
                head: self.shape_view,
            }),
            _ => None,
        };
        SaveData { recipe: self.recipe(), kind, name, origin: self.origin.clone(), work_file, shapes }
    }

    /// Opens a save file (see `save.rs` in the server). A still picture is
    /// loaded first, so that the recipe's keyframes have a picture to go
    /// on, and then gets its shapes back. A video gets the recipe's
    /// settings first, so that it is decoded only once, at the right size.
    fn load_save(&mut self, path: PathBuf, name: String, origin: Option<PathBuf>, recipe: serde_json::Value, shapes: Option<SavedShapes>) {
        let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        if STILL_EXT.contains(&ext.as_str()) {
            self.load(path, name);
            if !matches!(self.source, Source::Image(_)) {
                return;
            }
            self.origin = origin;
            self.apply_recipe(recipe);
            let Some(saved) = shapes else { return };
            let Some(m) = &self.model else { return };
            if saved.w != m.w || saved.h != m.h || saved.bg != m.bg {
                self.fail("The shapes in this save file do not fit the picture (it has changed since the save), so the picture starts again. The settings and keyframes were loaded.");
                return;
            }
            let Some(m) = &mut self.model else { return };
            let n = saved.shapes.len().min(saved.colors.len()).min(saved.scores.len()).min(self.settings.count);
            m.load_shapes(&saved.shapes[..n], &saved.colors[..n], &saved.scores[..n]);
            self.shape_view = saved.head.filter(|&h| h < n);
            self.playing = false;
            self.key_sig = None;
            self.sync_keys();
            if self.shape_view.is_some() {
                self.show_head_values();
            }
            self.dirty_pic = true;
        } else {
            self.clear_source();
            self.apply_recipe(recipe);
            self.load(path, name);
            self.origin = origin;
        }
    }

    fn load(&mut self, path: PathBuf, name: String) {
        self.clear_source();
        self.error = None;
        self.render_file = None;
        let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        let info = if STILL_EXT.contains(&ext.as_str()) {
            None
        } else {
            match video::probe(&path) {
                Ok(i) => i,
                Err(e) => {
                    self.fail(e);
                    return;
                }
            }
        };
        match info {
            Some(info) => self.start_video(path, name, info),
            None => {
                self.source = Source::Image(ImageSrc { path, name });
                self.start_image(true);
            }
        }
    }

    /// An image sequence: the pictures in `dir` in name order become the
    /// frames of a video.
    fn load_sequence(&mut self, dir: PathBuf, name: String) {
        self.clear_source();
        self.error = None;
        self.render_file = None;
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map(|r| r.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.is_file()).collect())
            .unwrap_or_default();
        files.sort();
        if files.is_empty() {
            let _ = std::fs::remove_dir_all(&dir);
            return self.fail("The image sequence has no pictures.");
        }
        let first = match load::open_image(&files[0].to_string_lossy()) {
            Ok(i) => i,
            Err(_) => {
                let _ = std::fs::remove_dir_all(&dir);
                return self.fail(format!("Could not read the first picture of {name}."));
            }
        };
        let fps = self.settings.seq_fps;
        let info = VideoInfo {
            fps_text: format!("{fps}"),
            fps,
            duration: files.len() as f64 / fps,
            has_audio: false,
            width: first.width(),
            height: first.height(),
        };
        self.src_dims = (info.width, info.height);
        self.decode_video(dir, name, info, Some(files));
    }

    /// True when a setting changed that only "Restart" applies. An empty
    /// seed (random) or the seed already in use needs no restart, so ticking
    /// "Manual seed" keeps the current picture.
    fn needs_restart(&self) -> bool {
        let (k, a) = (self.settings.restart_key(), &self.applied);
        let seed_ok = k.2.is_empty() || k.2 == self.used_seed.to_string();
        self.mask_stale || k.0 != a.0 || k.1 != a.1 || k.3 != a.3 || !seed_ok
    }

    fn seed(&self) -> u64 {
        self.settings.seed.parse().unwrap_or_else(|_| now_seed())
    }

    /// Background for a new search: the settings' color, or the average
    /// color of `target` when it is empty.
    fn bg_for(&self, target: &[u8]) -> [u8; 4] {
        bg_from(&self.settings.background, target)
    }

    /// Give the model the shape rules from the settings and the area: the
    /// mask of the frame in the model, or the painted area (stretched to
    /// the working size).
    fn push_constraints(&mut self) {
        self.area_empty = false;
        let Some((mw, mh)) = self.model.as_ref().map(|m| (m.w, m.h)) else {
            return;
        };
        let mut c = self.settings.constraints();
        let frame = self.video().map_or(0, |v| v.cur);
        let source = match (&self.mask_file, &self.mask) {
            // After the last mask there is no limit.
            (Some(f), _) => (frame < f.count).then_some(AreaSource::File { index: frame, invert: self.mask_file_invert }),
            (None, Some(m)) => Some(AreaSource::Painted(m.clone())),
            (None, None) => None,
        };
        if let Some(source) = source {
            // Smooth keyframes come here for every shape. Making the area
            // again each time would slow the build down.
            let detail = self.settings.c_area == "detail";
            let size = (mw, mh);
            if !self.built_area.as_ref().is_some_and(|b| b.source == source && b.size == size && b.detail == detail) {
                let from_file = matches!(source, AreaSource::File { .. });
                let read;
                let (sw, sh, src) = match &source {
                    AreaSource::Painted(m) => (m.0, m.1, &m.2),
                    AreaSource::File { index, invert } => match self.read_mask(*index, *invert) {
                        Ok(m) => {
                            read = m;
                            (read.0, read.1, &read.2)
                        }
                        Err(e) => return self.fail(e),
                    },
                };
                let (w, h) = (mw as usize, mh as usize);
                let gray: Vec<u8> = (0..w * h).map(|i| src[(i / w * sh / h) * sw + (i % w) * sw / w]).collect();
                let (made_mask, made_detail) = if !detail {
                    (Mask::new(mw, mh, &gray).map(std::sync::Arc::new), None)
                } else if from_file {
                    (None, Some(std::sync::Arc::new(Detail::from_gray(mw, mh, &gray))))
                } else {
                    (None, Detail::new(mw, mh, &gray).map(std::sync::Arc::new))
                };
                let empty = from_file && !detail && gray.iter().all(|&g| g < 128);
                self.built_area = Some(BuiltArea { source, empty, size, detail, mask: made_mask, detail_map: made_detail });
            }
            if let Some(b) = &self.built_area {
                c.mask = b.mask.clone();
                c.detail = b.detail_map.clone();
                self.area_empty = b.empty;
            }
        }
        if let Some(m) = &mut self.model {
            m.set_constraints(c);
        }
    }

    // --------------------------------------------------------- mask file

    /// Starts reading a mask video, or mask pictures in order.
    fn load_mask(&mut self, files: Vec<PathBuf>, name: String, owned: Option<PathBuf>) {
        self.remove_mask_file();
        self.mask_file_invert = false;
        self.mask_file_changed();
        self.error = None;
        match self.start_mask(&files, &name) {
            Ok((job, raw, w, h, expected)) => self.mask_decode = Some(MaskDecode { job, name, raw, w, h, expected, owned }),
            Err(e) => {
                if let Some(p) = owned {
                    remove_path(&p);
                }
                self.fail(e);
            }
        }
    }

    fn start_mask(&self, files: &[PathBuf], name: &str) -> Result<(Decoder, PathBuf, u32, u32, f64), String> {
        if matches!(self.source, Source::None) && self.decode.is_none() || self.camera {
            return Err("Load a picture or a video first, then its mask.".into());
        }
        let first = files.first().ok_or("There are no mask pictures.")?;
        let ext = first.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        let info = if files.len() > 1 || STILL_EXT.contains(&ext.as_str()) { None } else { video::probe(first)? };
        let (sw, sh, expected) = match &info {
            Some(i) => (i.width, i.height, (i.duration * i.fps).max(1.0)),
            None => {
                let img = load::open_image(&first.to_string_lossy()).map_err(|_| format!("Could not read the mask {name}."))?;
                (img.width(), img.height(), files.len() as f64)
            }
        };
        let (w, h) = video::fit(sw, sh, MASK_SIZE);
        if expected * (w * h) as f64 > MAX_DECODE_BYTES {
            return Err(format!("The mask {name} is too long."));
        }
        let raw = self.tmp.join("mask.gray");
        let job = match &info {
            Some(i) => Decoder::Ffmpeg(video::start_decode(first, i, w, h, "gray", &raw)?),
            None => read_pictures(files.to_vec(), w, h, true, raw.clone()),
        };
        Ok((job, raw, w, h, expected))
    }

    /// Takes over the masks when they are all read.
    fn poll_mask(&mut self) {
        let Some(d) = &mut self.mask_decode else { return };
        self.dirty_status = true;
        let Some(res) = d.job.poll() else { return };
        let d = self.mask_decode.take().unwrap();
        if let Some(p) = &d.owned {
            remove_path(p);
        }
        let count = std::fs::metadata(&d.raw).map(|m| m.len()).unwrap_or(0) as usize / (d.w * d.h) as usize;
        if res.is_err() || count == 0 {
            let _ = std::fs::remove_file(&d.raw);
            return self.fail(format!("Could not read the mask {}: {}", d.name, res.err().unwrap_or_default()));
        }
        self.mask_file = Some(MaskFile { name: d.name, raw: d.raw, w: d.w as usize, h: d.h as usize, count });
        self.mask_file_changed();
    }

    /// Forgets the mask file, or stops reading it.
    fn remove_mask_file(&mut self) {
        if let Some(mut d) = self.mask_decode.take() {
            d.job.kill();
            let _ = std::fs::remove_file(&d.raw);
            if let Some(p) = &d.owned {
                remove_path(p);
            }
        }
        if let Some(f) = self.mask_file.take() {
            let _ = std::fs::remove_file(&f.raw);
            self.mask_stale = self.has_work();
        }
        self.built_area = None;
        self.dirty_status = true;
    }

    /// Uses the changed mask file for the shapes from now on.
    fn mask_file_changed(&mut self) {
        if self.mask_file.is_some() {
            self.mask_stale = self.has_work();
        }
        self.built_area = None;
        self.push_constraints();
        self.dirty_status = true;
    }

    /// Mask `i` of the mask file.
    fn read_mask(&self, i: usize, invert: bool) -> Result<MaskData, String> {
        let f = self.mask_file.as_ref().ok_or("no mask file")?;
        let mut buf = vec![0u8; f.w * f.h];
        let mut file = File::open(&f.raw).map_err(|e| format!("reading masks: {e}"))?;
        file.seek(SeekFrom::Start((i * buf.len()) as u64)).map_err(|e| format!("reading masks: {e}"))?;
        file.read_exact(&mut buf).map_err(|e| format!("reading mask {}: {e}", i + 1))?;
        if invert {
            buf.iter_mut().for_each(|g| *g = 255 - *g);
        }
        Ok((f.w, f.h, buf))
    }

    fn new_model(&mut self, target: Vec<u8>, w: i32, h: i32) -> bool {
        let bg = self.bg_for(&target);
        let seed = self.seed();
        // Free the old model's GPU setup first, so two large ones are never
        // held at once.
        self.model = None;
        match Model::new(target, w, h, bg, PREVIEW, self.settings.search(), seed) {
            Ok(m) => {
                self.used_seed = seed;
                self.model = Some(m);
                self.build_time = Duration::ZERO;
                self.mask_stale = false;
                // A new build starts with a full first frame in "reuse" mode.
                self.reuse_base = None;
                self.push_constraints();
                // A new build starts its own "real time" clock. An old one
                // would be in the past and leave the first frames empty.
                self.rt_due = None;
                self.applied = self.settings.restart_key();
                self.dirty_pic = true;
                self.publish_original();
                true
            }
            Err(e) => {
                self.fail(format!("GPU: {e}"));
                false
            }
        }
    }

    /// "Restart" of a still picture when the working size and the score are
    /// the same: no need to read the file or set up the GPU again.
    fn reuse_model(&mut self) -> bool {
        let key = self.settings.restart_key();
        if key.0 != self.applied.0 || key.3 != self.applied.3 {
            return false;
        }
        let Some(m) = &self.model else { return false };
        let (bg, seed) = (self.bg_for(m.target()), self.seed());
        let search = self.settings.search();
        let Some(m) = &mut self.model else { return false };
        m.set_search(search);
        m.restart(bg, seed);
        self.used_seed = seed;
        self.build_time = Duration::ZERO;
        self.mask_stale = false;
        self.push_constraints();
        self.rt_due = None;
        self.applied = key;
        self.dirty_pic = true;
        true
    }

    /// (Re)starts the search on the loaded image. `fresh_file` sets the
    /// output size to the picture's own size.
    fn start_image(&mut self, fresh_file: bool) {
        if !matches!(self.source, Source::Image(_)) {
            return;
        }
        let started = if !fresh_file && self.reuse_model() {
            true
        } else {
            let Source::Image(src) = &self.source else { return };
            let img = match load::open_image(&src.path.to_string_lossy()) {
                Ok(i) => i,
                Err(e) => {
                    let name = src.name.clone();
                    let e = e.replace(&format!("{}: ", src.path.display()), "");
                    self.clear_source();
                    self.fail(format!("Could not read {name}. It is not a picture or video this program can open. ({e})"));
                    return;
                }
            };
            if fresh_file {
                self.src_dims = (img.width(), img.height());
                self.resolve_out();
                self.fix_format();
            }
            let img = load::shrink(img, self.settings.work_size);
            let (target, w, h) = load::premultiplied(&img);
            self.new_model(target, w, h)
        };
        self.shape_view = None;
        self.key_sig = None;
        self.sync_keys();
        self.start_state = (self.settings.clone(), self.mask.clone());
        if started {
            self.playing = true;
        }
    }

    fn start_video(&mut self, path: PathBuf, name: String, info: VideoInfo) {
        self.src_dims = (info.width, info.height);
        self.decode_video(path, name, info, None);
    }

    /// Decodes every frame at working size into one raw file. `files` is
    /// the picture list of an image sequence, None for a video.
    fn decode_video(&mut self, path: PathBuf, name: String, info: VideoInfo, files: Option<Vec<PathBuf>>) {
        self.resolve_out();
        self.restart_view = None;
        let (w, h) = video::fit(info.width, info.height, self.settings.work_size);
        let expected = (info.duration * info.fps).max(1.0);
        let bytes = expected * (w * h * 4) as f64;
        if bytes > MAX_DECODE_BYTES {
            remove_path(&path);
            self.fail(format!(
                "{name} is too long: it would need {:.1} GB of temp space (the limit is 4 GB, about 15 minutes at 30 fps). Try a shorter clip or a smaller working size.",
                bytes / 1e9
            ));
            return;
        }
        let raw = self.tmp.join("frames.rgba");
        let job = match &files {
            Some(list) => Ok(read_pictures(list.clone(), w, h, false, raw.clone())),
            None => video::start_decode(&path, &info, w, h, "rgba", &raw).map(Decoder::Ffmpeg),
        };
        match job {
            Ok(job) => self.decode = Some(Decode { job, files, path, name, info, raw, w, h, expected }),
            Err(e) => {
                remove_path(&path);
                self.fail(e);
            }
        }
    }

    fn decode_progress(&self) -> Option<f64> {
        let d = self.decode.as_ref()?;
        let size = std::fs::metadata(&d.raw).map(|m| m.len()).unwrap_or(0) as f64;
        Some((size / (d.expected * (d.w * d.h * 4) as f64)).min(1.0))
    }

    fn poll_decode(&mut self) {
        let Some(d) = &mut self.decode else { return };
        match d.job.poll() {
            None => {
                self.dirty_status = true;
            }
            Some(res) => {
                let d = self.decode.take().unwrap();
                let keep = self.restart_view.take().unwrap_or(0);
                let frame_bytes = (d.w * d.h * 4) as u64;
                let n = std::fs::metadata(&d.raw).map(|m| m.len()).unwrap_or(0) / frame_bytes;
                if res.is_err() || n == 0 {
                    let _ = std::fs::remove_file(&d.raw);
                    remove_path(&d.path);
                    self.fail(format!("Could not decode {}: {}", d.name, res.err().unwrap_or_default()));
                    return;
                }
                let keep = if self.settings.chained() { 0 } else { keep.min(n as usize - 1) };
                let v = VideoSrc {
                    path: d.path,
                    files: d.files,
                    name: d.name,
                    info: d.info,
                    raw: d.raw,
                    w: d.w,
                    h: d.h,
                    frames: vec![FrameData::default(); n as usize],
                    cur: keep,
                    view: keep,
                    frontier: 0,
                    clock: None,
                    bg0: [0; 4],
                    pass2: Vec::new(),
                    pass2_next: 0,
                    end1: None,
                };
                self.source = Source::Video(v);
                self.start_frames_at(keep);
                self.fix_format();
                self.dirty_status = true;
            }
        }
    }

    /// Frame `i` of the video at working size, premultiplied.
    fn read_frame(&self, i: usize) -> Result<Vec<u8>, String> {
        let v = self.video().ok_or("no video")?;
        let n = (v.w * v.h * 4) as usize;
        let mut buf = vec![0u8; n];
        let mut f = File::open(&v.raw).map_err(|e| format!("reading frames: {e}"))?;
        f.seek(SeekFrom::Start((i * n) as u64)).map_err(|e| format!("reading frames: {e}"))?;
        f.read_exact(&mut buf).map_err(|e| format!("reading frame {i}: {e}"))?;
        load::premultiply(&mut buf);
        Ok(buf)
    }

    /// "Restart": start the search again with the current settings. For a
    /// video, every frame's shapes are cleared, and a new working size
    /// decodes the video again.
    fn restart(&mut self) {
        self.render_file = None;
        match &self.source {
            Source::Image(_) => self.start_image(false),
            Source::Video(v) => {
                let (w, _) = video::fit(v.info.width, v.info.height, self.settings.work_size);
                if w != v.w {
                    let Source::Video(v) = std::mem::replace(&mut self.source, Source::None) else { unreachable!() };
                    let _ = std::fs::remove_file(&v.raw);
                    self.model = None;
                    self.playing = false;
                    let view = v.view;
                    self.decode_video(v.path, v.name, v.info, v.files);
                    if self.decode.is_some() {
                        self.restart_view = Some(view);
                    }
                } else {
                    self.reset_video_frames();
                }
            }
            Source::None => {}
        }
    }

    /// Clears every frame's shapes and starts again. "Fresh" mode stays on
    /// the frame the playhead is on. "Build on" mode goes back to frame 0,
    /// because every frame there needs the frames before it.
    fn reset_video_frames(&mut self) {
        let build_on = self.settings.chained();
        self.saver.clear();
        let _ = std::fs::remove_dir_all(self.tmp.join("built"));
        self.shown_cached = None;
        self.rt_due = None;
        self.loop_pass = LoopState::Idle;
        self.reuse_base = None;
        let Source::Video(v) = &mut self.source else { return };
        for f in &mut v.frames {
            *f = FrameData::default();
        }
        v.pass2.clear();
        v.pass2_next = 0;
        v.end1 = None;
        let keep = if build_on { 0 } else { v.view.min(v.frames.len().saturating_sub(1)) };
        v.cur = keep;
        v.view = keep;
        v.frontier = 0;
        if v.clock.is_some() {
            v.clock = Some((Instant::now(), keep));
        }
        self.start_frames_at(keep);
    }

    /// Starts a new model on frame `keep`. The background of frame 0 is
    /// kept for "build on" mode.
    fn start_frames_at(&mut self, keep: usize) {
        let Source::Video(v) = &self.source else { return };
        let (w, h) = (v.w as i32, v.h as i32);
        let first = match self.read_frame(0) {
            Ok(t) => t,
            Err(e) => return self.fail(e),
        };
        let bg = self.bg_for(&first);
        if let Source::Video(v) = &mut self.source {
            v.bg0 = bg;
        }
        let target = if keep == 0 {
            first
        } else {
            match self.read_frame(keep) {
                Ok(t) => t,
                Err(e) => return self.fail(e),
            }
        };
        self.new_model(target, w, h);
    }

    // ------------------------------------------------------------- video

    /// "Fresh" mode: save the loaded frame's shapes and load frame `i`.
    fn switch_to(&mut self, i: usize) {
        let count = self.settings.count;
        let Some(m) = &mut self.model else { return };
        let Source::Video(v) = &mut self.source else { return };
        if v.cur == i && m.shapes.len() <= count {
            return;
        }
        let fd = &mut v.frames[v.cur];
        fd.shapes = m.shapes.clone();
        fd.colors = m.colors.clone();
        fd.scores = m.scores.clone();
        fd.contrast = m.contrast;
        fd.time = self.build_time;
        let target = match self.read_frame(i) {
            Ok(t) => t,
            Err(e) => return self.fail(e),
        };
        let bg = bg_from(&self.applied.1, &target);
        if let Source::Video(v) = &mut self.source {
            v.cur = i;
        }
        self.push_constraints();
        let (Some(m), Source::Video(v)) = (&mut self.model, &mut self.source) else { return };
        let fd = &mut v.frames[i];
        fd.shapes.truncate(count);
        fd.colors.truncate(count);
        fd.scores.truncate(count);
        m.set_target(target, bg, None);
        m.load_shapes(&fd.shapes, &fd.colors, &fd.scores);
        self.build_time = fd.time;
        self.dirty_pic = true;
        self.publish_original();
    }

    fn step(&mut self) {
        self.sync_keys();
        if let Some(m) = &mut self.model {
            let t0 = Instant::now();
            m.step(self.settings.mode, self.settings.alpha, 0);
            self.build_time += t0.elapsed();
            self.dirty_pic = true;
            self.dirty_status = true;
        }
    }

    /// "Build on" mode: the frontier frame is full. Keep it and start the
    /// next frame from its picture.
    fn finish_frontier(&mut self) {
        if self.pass2_building() {
            return self.finish_pass2();
        }
        let Some(m) = &mut self.model else { return };
        let Source::Video(v) = &mut self.source else { return };
        let i = v.frontier;
        v.frames[i] = FrameData { shapes: m.shapes.clone(), colors: m.colors.clone(), scores: m.scores.clone(), contrast: m.contrast, time: self.build_time };
        self.build_time = Duration::ZERO;
        if self.settings.bg_save {
            self.saver.put(i, m.canvas.clone());
        } else {
            let dir = self.tmp.join("built");
            let _ = std::fs::create_dir_all(&dir);
            let bytes = jpeg(&load::pixmap_to_rgba(&m.canvas), 85);
            if let Err(e) = std::fs::write(dir.join(format!("{i}.jpg")), bytes) {
                return self.fail(format!("writing the frame cache: {e}"));
            }
        }
        v.frontier += 1;
        // A new frame makes the loop frames out of date.
        self.loop_pass = LoopState::Idle;
        v.pass2.clear();
        v.pass2_next = 0;
        v.end1 = None;
        if v.frontier >= v.frames.len() {
            v.end1 = Some((m.current().to_vec(), m.canvas.clone()));
        }
        let (next, bg0) = (v.frontier, v.bg0);
        if next < v.frames.len() {
            let target = match self.read_frame(next) {
                Ok(t) => t,
                Err(e) => return self.fail(e),
            };
            v_cur(&mut self.source, next);
            // The mask of the next frame, before shapes are reused on it.
            self.push_constraints();
            let s = &self.settings;
            let limit = if s.reuse_add == "fixed" { s.count.saturating_sub(s.reuse_new()) } else { s.count };
            let (reuse, nudge, alpha) = (s.reuse, s.reuse_nudge, s.alpha);
            let Some(m) = &mut self.model else { return };
            if reuse {
                // Start on the plain background with the last frame's shapes.
                let t0 = Instant::now();
                let (mut shapes, colors, scores) = (m.shapes.clone(), m.colors.clone(), m.scores.clone());
                if self.area_empty {
                    shapes.clear();
                }
                m.set_target(target, bg0, None);
                self.reuse_base = Some(m.reuse_shapes(&shapes, &colors, &scores, limit, nudge, alpha));
                self.build_time = t0.elapsed();
            } else {
                let start = (m.current().to_vec(), m.canvas.clone());
                m.set_target(target, bg0, Some(start));
            }
            self.publish_original();
        }
        self.dirty_status = true;
        self.dirty_pic = true;
    }

    /// "Loop video": start the second build at frame 0, on top of the
    /// last frame's picture of the first build.
    fn start_pass2(&mut self) {
        let target = match self.read_frame(0) {
            Ok(t) => t,
            Err(e) => return self.fail(e),
        };
        v_cur(&mut self.source, 0);
        self.push_constraints();
        let (Some(m), Source::Video(v)) = (&mut self.model, &mut self.source) else { return };
        let start = v.end1.clone().unwrap_or_else(|| (m.current().to_vec(), m.canvas.clone()));
        v.pass2 = vec![FrameData::default(); v.frames.len()];
        v.pass2_next = 0;
        m.set_target(target, v.bg0, Some(start));
        self.build_time = Duration::ZERO;
        self.publish_original();
        self.dirty_status = true;
    }

    /// "Loop video": a frame of the second build is done. Keep it and start
    /// the next frame from its picture.
    fn finish_pass2(&mut self) {
        let (Some(m), Source::Video(v)) = (&mut self.model, &mut self.source) else { return };
        let i = v.pass2_next;
        v.pass2[i] = FrameData { shapes: m.shapes.clone(), colors: m.colors.clone(), scores: m.scores.clone(), contrast: m.contrast, time: self.build_time };
        self.build_time = Duration::ZERO;
        v.pass2_next += 1;
        let next = v.pass2_next;
        if next < v.frames.len() {
            let target = match self.read_frame(next) {
                Ok(t) => t,
                Err(e) => return self.fail(e),
            };
            v_cur(&mut self.source, next);
            self.push_constraints();
            let (Some(m), Source::Video(v)) = (&mut self.model, &mut self.source) else { return };
            let start = (m.current().to_vec(), m.canvas.clone());
            m.set_target(target, v.bg0, Some(start));
            self.publish_original();
        }
        self.dirty_status = true;
    }

    /// Moves the playhead by the playback clock. Loops at the end. In
    /// "build on" mode the playhead waits at the first unfinished frame.
    fn advance_clock(&mut self) {
        let build_on = self.settings.chained();
        let Source::Video(v) = &mut self.source else { return };
        let Some((t0, f0)) = v.clock else { return };
        let n = v.frames.len();
        let mut due = f0 + (t0.elapsed().as_secs_f64() * v.info.fps) as usize;
        if build_on && v.frontier < n && due > v.frontier {
            due = v.frontier;
            v.clock = Some((Instant::now(), due));
        } else if due >= n {
            due %= n;
            v.clock = Some((Instant::now(), due));
        }
        if due != v.view {
            v.view = due;
            self.dirty_pic = true;
            self.dirty_status = true;
            if !build_on {
                self.switch_to(due);
            }
        }
    }

    // ----------------------------------------------------------- the tick

    fn tick(&mut self) {
        self.poll_mask();
        if let Some(e) = self.saver.take_error() {
            self.fail(e);
        }
        if self.decode.is_some() {
            return self.poll_decode();
        }
        if self.render.is_some() {
            if self.building_paused() {
                return;
            }
            return self.render_tick();
        }
        if self.model.is_none() {
            return;
        }
        match &self.source {
            Source::Image(_) => {
                if self.playing {
                    if !self.full() {
                        self.step();
                    }
                    if self.stop_at.is_some_and(|n| self.shape_count() >= n) {
                        self.stop_at = None;
                        self.playing = false;
                        self.dirty_status = true;
                    }
                    // Camera: the next frame starts a new shape list, so
                    // a full one only waits for it.
                    if self.full() && !self.camera {
                        self.playing = false;
                        self.dirty_status = true;
                    }
                }
            }
            Source::Video(_) if self.settings.chained() => {
                if self.playing {
                    self.advance_clock();
                }
                let Source::Video(v) = &self.source else { return };
                if v.frontier < v.frames.len() || self.pass2_building() {
                    if !self.building_paused() {
                        self.build_frontier();
                    }
                } else if self.loop_pending() {
                    self.loop_step();
                }
            }
            Source::Video(_) => {
                if self.playing {
                    self.advance_clock();
                }
                if !self.full() {
                    self.step();
                }
            }
            Source::None => {}
        }
    }

    // ------------------------------------------------------------ render

    fn start_render(&mut self, dir: Option<PathBuf>) {
        if self.render.is_some() || self.decode.is_some() {
            return;
        }
        if self.mask_decode.is_some() {
            return self.fail("The masks are still being read. Render when they are loaded.");
        }
        let renders = dir.unwrap_or_else(|| self.renders.clone());
        let Some(v) = self.video() else { return };
        let fmt = self.settings.export_fmt.clone();
        let (sw, sh, scale) = model::output_size(v.w as i32, v.h as i32, self.settings.out_size);
        let (ow, oh) = if fmt.ends_with("-seq") { (sw.max(1), sh.max(1)) } else { ((sw & !1).max(2), (sh & !1).max(2)) };
        let (fps_text, bg0) = (v.info.fps_text.clone(), v.bg0);
        let naming = self.naming();
        if let Err(e) = std::fs::create_dir_all(&renders) {
            return self.fail(format!("could not make {}: {e}", renders.display()));
        }
        *self.render_dir.lock().unwrap() = renders.clone();
        let sink = match fmt.as_str() {
            "png-seq" | "jpg-seq" | "svg-seq" => {
                let ext: &'static str = match fmt.as_str() {
                    "png-seq" => "png",
                    "jpg-seq" => "jpg",
                    _ => "svg",
                };
                let dir = export::unique(&renders, &naming.single(), "");
                if let Err(e) = std::fs::create_dir_all(&dir) {
                    return self.fail(format!("could not make {}: {e}", dir.display()));
                }
                Sink::Files { dir, fmt: ext, writer: FileWriter::new(ext, bg0), naming }
            }
            _ => {
                let container: &'static str = match fmt.as_str() {
                    "webm" => "webm",
                    "gif" => "gif",
                    _ => "mp4",
                };
                let final_path = export::unique(&renders, &naming.single(), container);
                let file = final_path.file_name().unwrap().to_string_lossy().to_string();
                let video_only = renders.join(format!(".{file}.video.{container}"));
                match video::start_encode(ow, oh, &fps_text, &video_only, container) {
                    Ok((child, stdin)) => Sink::Video { child, stdin, video_only, final_path, container },
                    Err(e) => return self.fail(e),
                }
            }
        };
        let svg = matches!(sink, Sink::Files { fmt: "svg", .. });
        let build_on = self.settings.chained();
        let out = (build_on && !svg).then(|| model::blank_canvas(ow, oh, bg0));
        let acc = (build_on && svg).then(|| (Vec::new(), Vec::new()));
        self.playing = false;
        if let Source::Video(v) = &mut self.source {
            v.clock = None;
        }
        self.render_file = None;
        self.rt_due = None;
        self.render = Some(RenderJob { next: 0, lap: 0, sink, acc, out, ow, oh, scale, started: Instant::now(), first: 0 });
    }

    fn cancel_render(&mut self) {
        if let Some(r) = self.render.take() {
            match r.sink {
                Sink::Video { mut child, stdin, video_only, .. } => {
                    drop(stdin);
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = std::fs::remove_file(&video_only);
                }
                Sink::Files { dir, writer, .. } => {
                    let _ = writer.finish();
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
        }
    }

    /// True when the render needs a drawn picture for each frame (not SVG).
    fn render_wants_pixels(&self) -> bool {
        !matches!(self.render.as_ref().map(|r| &r.sink), Some(Sink::Files { fmt: "svg", .. }))
    }

    fn write_frame(&mut self, frame: Payload) -> Result<(), String> {
        let r = self.render.as_mut().unwrap();
        let i = r.next as u64;
        match (&mut r.sink, frame) {
            (Sink::Video { stdin, .. }, Payload::Pixels(pm)) => {
                stdin.write_all(pm.data()).map_err(|e| format!("ffmpeg stopped taking frames: {e}"))?;
            }
            (Sink::Files { dir, fmt, writer, naming }, p) => {
                writer.send(dir.join(format!("{}.{fmt}", naming.frame(i))), p)?;
            }
            _ => return Err("wrong frame type for this render".into()),
        }
        r.next += 1;
        self.dirty_status = true;
        Ok(())
    }

    fn render_tick(&mut self) {
        let build_on = self.settings.chained();
        let reuse = self.settings.reuse;
        let Source::Video(v) = &self.source else { return self.cancel_render() };
        let n = v.frames.len();
        let i = self.render.as_ref().unwrap().next;
        // "Loop video": the render first draws laps without saving, so the
        // saved lap starts on the last frame's picture.
        let looping = self.looping();
        let need = self.render_laps().unwrap_or(u32::MAX);
        if i >= n {
            if looping {
                if need == u32::MAX {
                    if self.pass2_building() {
                        return self.build_frontier();
                    }
                    return self.loop_step();
                }
                let r = self.render.as_mut().unwrap();
                if r.lap < need {
                    r.lap += 1;
                    r.next = 0;
                    if r.lap == need {
                        r.started = Instant::now();
                    }
                    self.dirty_status = true;
                    return;
                }
            }
            return self.finish_render();
        }
        let lap = self.render.as_ref().unwrap().lap;
        let silent = looping && lap < need;
        let pixels = self.render_wants_pixels();
        let result = if build_on {
            if i < v.frontier {
                // "Loop video": the first lap is the first build, the
                // rest are the second build.
                let fd = if looping && lap > 0 { v.pass2[i].clone() } else { v.frames[i].clone() };
                let r = self.render.as_mut().unwrap();
                let bg0 = v.bg0;
                // "Reuse" mode: every frame is its own picture.
                if reuse {
                    if let Some(out) = &mut r.out {
                        *out = model::blank_canvas(r.ow, r.oh, bg0);
                    }
                    if let Some((shapes, colors)) = &mut r.acc {
                        shapes.clear();
                        colors.clear();
                    }
                }
                let frame = if pixels {
                    let out = r.out.as_mut().unwrap();
                    model::draw_shapes(out, &fd.shapes, &fd.colors, r.scale);
                    (!silent).then(|| Payload::Pixels(out.clone()))
                } else {
                    let (shapes, colors) = r.acc.as_mut().unwrap();
                    shapes.extend_from_slice(&fd.shapes);
                    colors.extend_from_slice(&fd.colors);
                    (!silent).then(|| Payload::Svg(model::svg_of(r.ow, r.oh, r.scale, bg0, shapes, colors)))
                };
                let res = match frame {
                    Some(frame) => self.write_frame(frame),
                    None => {
                        r.next += 1;
                        self.dirty_status = true;
                        Ok(())
                    }
                };
                if let Source::Video(v) = &mut self.source {
                    v.view = i;
                }
                self.dirty_pic = true;
                self.rt_due = None;
                res
            } else {
                if let Source::Video(v) = &mut self.source {
                    v.view = v.frontier.min(n - 1);
                }
                self.build_frontier();
                Ok(())
            }
        } else {
            if v.cur != i {
                if let Source::Video(v) = &mut self.source {
                    v.view = i;
                }
                self.switch_to(i);
            }
            if !self.full() {
                self.step();
                Ok(())
            } else {
                let m = self.model.as_ref().unwrap();
                let r = self.render.as_ref().unwrap();
                let frame = if pixels {
                    let mut pm = model::blank_canvas(r.ow, r.oh, m.bg);
                    model::draw_shapes(&mut pm, &m.shapes, &m.colors, r.scale);
                    Payload::Pixels(pm)
                } else {
                    Payload::Svg(model::svg_of(r.ow, r.oh, r.scale, m.bg, &m.shapes, &m.colors))
                };
                self.write_frame(frame)
            }
        };
        if let Err(e) = result {
            let mut msg = e;
            if let Some(r) = self.render.take() {
                match r.sink {
                    Sink::Video { child, stdin, video_only, .. } => {
                        drop(stdin);
                        if let Err(e2) = video::finish_encode(child) {
                            msg = e2;
                        }
                        let _ = std::fs::remove_file(&video_only);
                    }
                    Sink::Files { dir, writer, .. } => {
                        let _ = writer.finish();
                        let _ = std::fs::remove_dir_all(&dir);
                    }
                }
            }
            self.fail(msg);
        }
    }

    fn finish_render(&mut self) {
        let r = self.render.take().unwrap();
        self.dirty_status = true;
        let (child, stdin, video_only, final_path, container) = match r.sink {
            Sink::Video { child, stdin, video_only, final_path, container } => (child, stdin, video_only, final_path, container),
            Sink::Files { dir, writer, .. } => {
                if let Err(e) = writer.finish() {
                    return self.fail(e);
                }
                self.render_file = dir.file_name().map(|n| n.to_string_lossy().to_string());
                self.render_folder = true;
                eprintln!("rendered {}", dir.display());
                return;
            }
        };
        drop(stdin);
        if let Err(e) = video::finish_encode(child) {
            let _ = std::fs::remove_file(&video_only);
            return self.fail(e);
        }
        let v = self.video().unwrap();
        let res = if v.info.has_audio && container != "gif" {
            let res = video::add_sound(&video_only, &v.path, &final_path, container);
            let _ = std::fs::remove_file(&video_only);
            res
        } else {
            std::fs::rename(&video_only, &final_path).map_err(|e| e.to_string())
        };
        match res {
            Ok(()) => {
                self.render_file = final_path.file_name().map(|n| n.to_string_lossy().to_string());
                self.render_folder = false;
                eprintln!("rendered {}", final_path.display());
            }
            Err(e) => self.fail(e),
        }
    }

    // ------------------------------------------------------------ export

    fn export_data(&self) -> Result<ExportData, String> {
        let Some(m) = &self.model else {
            return Err("Load a picture or a video first.".into());
        };
        if self.camera {
            return Err("A camera picture cannot be exported yet: its shapes are only those of the last frame.".into());
        }
        // A video: the frame on screen.
        let (stem, shapes, colors, bg) = match &self.source {
            Source::None => return Err("Load a picture or a video first.".into()),
            // A still picture: the shapes up to the timeline playhead.
            Source::Image(_) => {
                let n = self.shape_view.unwrap_or(m.shapes.len()).min(m.shapes.len());
                (self.naming().single(), m.shapes[..n].to_vec(), m.colors[..n].to_vec(), m.bg)
            }
            Source::Video(v) => {
                let i = v.view.min(v.frames.len().saturating_sub(1));
                let stem = self.naming().frame(i as u64);
                if self.settings.reuse {
                    // The frame's own shapes, on the background of frame 0.
                    if i < v.frontier {
                        (stem, v.frames[i].shapes.clone(), v.frames[i].colors.clone(), v.bg0)
                    } else {
                        (stem, m.shapes.clone(), m.colors.clone(), v.bg0)
                    }
                } else if self.settings.build_on {
                    // The picture is every shape of every frame up to this one.
                    let done = v.frontier.min(v.frames.len());
                    let mut parts: Vec<&FrameData> = Vec::new();
                    let mut live = false;
                    match self.loop_pass {
                        // "Loop video": the same laps as a render draws.
                        LoopState::Ready { laps } if self.settings.loop_video && v.pass2.len() == v.frames.len() => {
                            parts.extend(v.frames.iter());
                            for _ in 0..laps {
                                parts.extend(v.pass2.iter());
                            }
                            parts.extend(v.pass2[..=i].iter());
                        }
                        _ => {
                            parts.extend(v.frames[..done.min(i + 1)].iter());
                            live = i >= done;
                        }
                    }
                    let mut shapes = Vec::new();
                    let mut colors = Vec::new();
                    for f in parts {
                        shapes.extend_from_slice(&f.shapes);
                        colors.extend_from_slice(&f.colors);
                    }
                    if live {
                        shapes.extend_from_slice(&m.shapes);
                        colors.extend_from_slice(&m.colors);
                    }
                    (stem, shapes, colors, v.bg0)
                } else if i == v.cur {
                    (stem, m.shapes.clone(), m.colors.clone(), m.bg)
                } else {
                    let f = &v.frames[i];
                    let bg = bg_from(&self.applied.1, &self.read_frame(i)?);
                    (stem, f.shapes.clone(), f.colors.clone(), bg)
                }
            }
        };
        Ok(ExportData {
            stem,
            shapes,
            colors,
            bg,
            w: m.w,
            h: m.h,
            out_size: self.settings.out_size,
            recipe: self.recipe(),
        })
    }

    // ----------------------------------------------------------- publish

    /// Builds a small picture of the open file with few shapes of the kind
    /// `mode`, with the other settings as they are. The painted area is
    /// left out. The work itself does not change. Nothing else runs during
    /// this, so high search settings are cut and the time has a limit.
    fn try_mode(&mut self, mode: i32, frame: Option<usize>) -> Option<Vec<u8>> {
        const SIZE: f64 = 128.0;
        const SHAPES: usize = 80;
        const TIME: Duration = Duration::from_millis(700);
        // In "build on" and "reuse" mode the model holds the frame being
        // built, not the frame on screen.
        let full = match self.video() {
            Some(v) => self.read_frame(frame.unwrap_or(v.view)).map_err(|e| eprintln!("small picture: {e}")).ok()?,
            None => self.model.as_ref()?.target().to_vec(),
        };
        let m = self.model.as_ref()?;
        let k = (SIZE / m.w.max(m.h) as f64).min(1.0);
        let (w, h) = (((m.w as f64 * k).round() as u32).max(1), ((m.h as f64 * k).round() as u32).max(1));
        let big = image::RgbaImage::from_raw(m.w as u32, m.h as u32, full)?;
        let target = image::imageops::resize(&big, w, h, image::imageops::FilterType::Triangle).into_raw();
        let bg = self.bg_for(&target);
        let s = &self.settings;
        let (alpha, count) = (s.alpha, s.count.min(SHAPES));
        let top = Settings::default();
        let mut search = s.search();
        search.chains = search.chains.min(top.chains);
        search.random = search.random.min(top.random);
        search.age = search.age.min(top.age);
        search.k = search.k.min(top.k);
        // The same model serves all the kinds, one after the other.
        let same = self.try_model.as_ref().is_some_and(|(t, metric)| t.w == w as i32 && t.h == h as i32 && t.target() == target.as_slice() && *metric == s.metric);
        let made = match self.try_model.take() {
            Some((mut t, _)) if same => {
                t.set_search(search);
                t.restart(bg, 1);
                Ok(t)
            }
            _ => Model::new(target, w as i32, h as i32, bg, 256, search, 1),
        };
        let mut t = made.map_err(|e| eprintln!("small picture: {e}")).ok()?;
        t.set_constraints(s.constraints());
        let t0 = Instant::now();
        for _ in 0..count {
            t.step(mode, alpha, 0);
            if t0.elapsed() > TIME {
                break;
            }
        }
        let pic = jpeg(&load::pixmap_to_rgba(&t.canvas), 80);
        self.try_model = Some((t, s.metric.clone()));
        Some(pic)
    }

    fn publish_original(&mut self) {
        if let Some(m) = &self.model {
            let mut img = image::RgbaImage::from_raw(m.w as u32, m.h as u32, m.target().to_vec()).unwrap();
            for p in img.pixels_mut() {
                let a = p.0[3] as u32;
                if a > 0 && a < 255 {
                    for c in 0..3 {
                        p.0[c] = (p.0[c] as u32 * 255 / a).min(255) as u8;
                    }
                }
            }
            self.original_tx.send_replace(Arc::new(jpeg(&img, 90)));
            self.original_version += 1;
            self.dirty_status = true;
        }
    }

    /// Shape count, score and contrast of the frame on screen. In video
    /// mode the playhead can sit on a stored frame that is not in the model.
    fn shown_stats(&self) -> (usize, Option<f64>, f64, Duration) {
        let live = (self.shape_count(), self.model.as_ref().map(|m| m.score), self.model.as_ref().map_or(0.0, |m| m.contrast), self.build_time);
        let Some(v) = self.video() else { return live };
        let in_model = if self.settings.chained() { v.view == v.frontier } else { v.view == v.cur };
        match v.frames.get(v.view) {
            Some(f) if !in_model && !f.shapes.is_empty() => (f.shapes.len(), f.scores.last().copied(), f.contrast, f.time),
            Some(_) if !in_model => (0, None, 0.0, Duration::ZERO),
            _ => live,
        }
    }

    fn timeline(&self) -> String {
        let Some(v) = self.video() else { return String::new() };
        let build_on = self.settings.chained();
        v.frames
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let live = (!build_on && i == v.cur) || (build_on && i == v.frontier);
                let (n, full) = if live { (self.shape_count(), self.full()) } else { (f.shapes.len(), self.settings.done(f.shapes.len(), f.scores.last().copied(), f.contrast)) };
                if build_on && i < v.frontier || full {
                    '2'
                } else if n > 0 {
                    '1'
                } else {
                    '0'
                }
            })
            .collect()
    }

    fn status(&self) -> String {
        let m = self.model.as_ref();
        let (kind, name) = match &self.source {
            Source::None => ("none", String::new()),
            Source::Image(i) => ("image", i.name.clone()),
            Source::Video(v) => ("video", v.name.clone()),
        };
        let loading = self.decode.as_ref().map(|d| {
            let what = if d.files.is_some() { "Reading pictures of" } else { "Loading video" };
            json!({ "what": format!("{what} {}", d.name), "progress": self.decode_progress() })
        });
        let render = self.render.as_ref().map(|r| {
            let n = self.video().map_or(1, |v| v.frames.len());
            let done = r.next - r.first;
            let now = self.build_paused.filter(|_| self.building_paused()).unwrap_or_else(Instant::now);
            let el = now.saturating_duration_since(r.started).as_secs_f64();
            let eta = if done > 0 { Some(el / done as f64 * (n - r.next) as f64) } else { None };
            // "Loop video": the laps before the saved one.
            let prep = self.looping() && self.render_laps().is_none_or(|laps| r.lap < laps);
            json!({ "frame": r.next, "frames": n, "eta": if prep { None } else { eta }, "prep": prep })
        });
        let video = self.video().map(|v| {
            json!({
                "frames": v.frames.len(),
                "fps": v.info.fps,
                "view": v.view,
                "frontier": v.frontier,
                "timeline": self.timeline(),
                "sequence": v.files.is_some(),
                "loop_prep": self.loop_pending(),
                "pass2_next": v.pass2_next,
            })
        });
        let (ow, oh) = m.map_or((0, 0), |m| {
            let (w, h, _) = model::output_size(m.w, m.h, self.settings.out_size);
            if kind == "video" && !self.settings.export_fmt.ends_with("-seq") {
                ((w & !1).max(2), (h & !1).max(2))
            } else {
                (w, h)
            }
        });
        let shown = self.shown_stats();
        json!({
            "settings": self.settings,
            "keys": {
                "head": self.shape_view.unwrap_or(self.shape_count()),
                "viewing": self.shape_view.is_some(),
                "mask_rev": self.mask_rev,
                "values": self.keyed_values(self.shape_view.unwrap_or(self.shape_count())),
                "smooth": self.tracks.iter().filter(|(f, _)| BLENDED.contains(&f.as_str())).map(|(f, t)| (f.clone(), t.smooth)).collect::<std::collections::BTreeMap<_, _>>(),
                "tracks": self.tracks.iter().map(|(f, t)| (f.clone(), t.keys.keys().copied().collect::<Vec<_>>())).collect::<std::collections::BTreeMap<_, _>>(),
            },
            "needs_restart": m.is_some() && self.needs_restart(),
            "seed": m.map(|_| self.used_seed.to_string()),
            "kind": kind,
            "name": name,
            "load_id": self.load_id,
            "camera": self.camera,
            "mask_file": self.mask_file.as_ref().map(|f| json!({ "name": f.name, "count": f.count, "invert": self.mask_file_invert })),
            "mask_loading": self.mask_decode.as_ref().map(|d| {
                let size = std::fs::metadata(&d.raw).map(|m| m.len()).unwrap_or(0) as f64;
                json!({ "name": d.name, "progress": (size / (d.expected * (d.w * d.h) as f64)).min(1.0) })
            }),
            // The real place of the file is known (it came from the file browser).
            "origin": self.origin.is_some(),
            "ready": m.is_some(),
            "work": m.map(|m| [m.w, m.h]),
            "out": [ow, oh],
            "playing": self.playing,
            "build_paused": self.building_paused(),
            "shapes": shown.0,
            "score": shown.1,
            // Seconds spent adding this picture's shapes.
            "time": shown.3.as_secs_f64(),
            // Share of the picture's contrast that is matched, in percent.
            "matched": shown.1.filter(|_| shown.2 > 0.0).map(|sc| ((1.0 - sc / shown.2) * 100.0).clamp(0.0, 100.0)),
            // The score "Stop at match" stops this picture at, and whether
            // that is the fixed floor and not the percentage.
            "stop_score": self.settings.stop_score(shown.2),
            "stop_floor": self.settings.stop_floor > 0.0 && self.settings.stop_score(shown.2).is_some_and(|t| t <= self.settings.stop_floor),
            "gpu": m.map(|m| m.gpu_name().to_string()),
            "has_work": self.has_work(),
            "loading": loading,
            "render": render,
            "render_file": self.render_file,
            "render_folder": self.render_folder,
            "renders_dir": self.render_dir.lock().unwrap().display().to_string(),
            "name_example": self.name_example(),
            "error": self.error,
            "original": self.original_version,
            "video": video,
        })
        .to_string()
    }

    fn publish(&mut self, force: bool) {
        if !force && self.last_publish.elapsed() < PUBLISH_EVERY {
            return;
        }
        if !(self.dirty_pic || self.dirty_status || force) {
            return;
        }
        self.last_publish = Instant::now();
        if self.dirty_status || force {
            self.status_tx.send_replace(self.status());
            self.dirty_status = false;
        }
        if self.dirty_pic {
            self.dirty_pic = false;
            self.publish_picture();
        }
    }

    fn publish_picture(&mut self) {
        if self.model.is_none() {
            return;
        }
        if let (true, Source::Video(v)) = (self.settings.chained(), &self.source) {
            if v.view < v.frontier {
                if self.shown_cached == Some(v.view) {
                    return;
                }
                let looped = self.settings.loop_video && matches!(self.loop_pass, LoopState::Ready { .. });
                // Not saved yet ("save pictures in the background").
                if let Some(p) = (!looped).then(|| self.saver.get(v.view)).flatten() {
                    self.shown_cached = Some(v.view);
                    self.pics.put(Pic::Raw((*p).clone()));
                    return;
                }
                let file = if looped { format!("loop-{}.jpg", v.view) } else { format!("{}.jpg", v.view) };
                let path = self.tmp.join("built").join(file);
                if let Ok(b) = std::fs::read(path) {
                    self.shown_cached = Some(v.view);
                    self.pics.put(Pic::Jpeg(b));
                    return;
                }
            }
        }
        self.shown_cached = None;
        let view = self.shape_view;
        let Some(m) = &mut self.model else { return };
        let pic = match view {
            Some(n) => m.canvas_at(n),
            None => m.canvas.clone(),
        };
        self.pics.put(Pic::Raw(pic));
    }
}
