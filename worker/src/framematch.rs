//! Frame matching primitives for Match Scan.
//!
//! The goal is to decide which video frame (if any) shows the same picture as a
//! reference still, even when the two differ in framing (aspect ratio, letterbox
//! bars, anamorphic storage) or in grading (brightness, contrast, gamma, tint).
//!
//! * Geometry: every image is reduced to its *content rectangle* (bars removed,
//!   display aspect ratio applied) and then resampled to a small `GRID`x`GRID`
//!   luma thumbnail. Because a still and a video may show different slices of the
//!   same picture (e.g. a 16:9 still cut from a 4:3 frame), we also build a
//!   thumbnail of the larger image center-cropped to the other's aspect ratio and
//!   score every plausible pairing.
//! * Structure: thumbnails are turned into rank vectors (each pixel replaced by its
//!   rank within the thumbnail) and compared by correlation. That is Spearman
//!   correlation, which is unchanged by any monotonic tone curve, so brightness,
//!   contrast, gamma and (since only luma is used) hue/saturation grading all drop
//!   out of the comparison.

use rayon::prelude::*;
use std::io::{BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

pub const GRID: usize = 32;
pub const CELLS: usize = GRID * GRID;

/// Quantization scale for descriptors; a unit vector maps to a vector of squared
/// norm `DESC_SCALE^2` (kept well under i32::MAX so dot products cannot overflow).
const DESC_SCALE: f32 = 40000.0;
/// Thumbnails with less than this much luma standard deviation (0..255) are treated
/// as flat (black frames, fades): they carry no structure to match on.
const MIN_STD_DEV: f32 = 2.0;
/// Height stored for cached stills; width follows the content aspect ratio.
const STILL_STORE_HEIGHT: usize = 96;
/// Aspect ratios closer than this (relative) are considered the same framing.
const AR_TOLERANCE: f64 = 0.03;
/// Luma at or below this counts as "black bar" when detecting bars in stills.
const BAR_LUMA: u8 = 40;
const STILL_FORMAT_VERSION: u8 = 3;

/// A rectangle in fractions (0..1) of the frame it refers to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub const FULL: Rect = Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 };
}

pub fn ars_differ(a: f64, b: f64) -> bool {
    (a / b - 1.0).abs() > AR_TOLERANCE
}

/// The largest centered sub-rectangle of `r` (whose display aspect ratio is `r_ar`)
/// that has aspect ratio `target`.
pub fn center_crop_to_ar(r: Rect, r_ar: f64, target: f64) -> Rect {
    if !(target > 0.0) || !(r_ar > 0.0) {
        return r;
    }
    if target < r_ar {
        let w = r.w * target / r_ar;
        Rect { x: r.x + (r.w - w) / 2.0, y: r.y, w, h: r.h }
    } else {
        let h = r.h * r_ar / target;
        Rect { x: r.x, y: r.y + (r.h - h) / 2.0, w: r.w, h }
    }
}

// ---------------------------------------------------------------------------
// Grayscale images
// ---------------------------------------------------------------------------

pub struct GrayImage {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

/// Parses a binary PGM (P5, maxval 255) as produced by `ffmpeg -c:v pgm`.
pub fn parse_pgm(data: &[u8]) -> Option<GrayImage> {
    let mut pos = 0usize;
    let next_token = |pos: &mut usize| -> Option<String> {
        loop {
            while *pos < data.len() && data[*pos].is_ascii_whitespace() { *pos += 1; }
            if *pos < data.len() && data[*pos] == b'#' {
                while *pos < data.len() && data[*pos] != b'\n' { *pos += 1; }
            } else {
                break;
            }
        }
        let start = *pos;
        while *pos < data.len() && !data[*pos].is_ascii_whitespace() { *pos += 1; }
        if start == *pos { None } else { Some(String::from_utf8_lossy(&data[start..*pos]).into_owned()) }
    };
    if next_token(&mut pos)? != "P5" { return None; }
    let w: usize = next_token(&mut pos)?.parse().ok()?;
    let h: usize = next_token(&mut pos)?.parse().ok()?;
    let maxval: usize = next_token(&mut pos)?.parse().ok()?;
    if maxval != 255 || w == 0 || h == 0 { return None; }
    pos += 1; // single whitespace after maxval
    let px = data.get(pos..pos + w * h)?.to_vec();
    Some(GrayImage { w, h, px })
}

/// Finds the picture area of an image by trimming near-black bars from each side.
/// Sparse bright pixels inside a bar (burned-in subtitles, logos) are tolerated.
pub fn detect_content_rect(img: &GrayImage) -> Rect {
    let (w, h) = (img.w, img.h);
    let row_is_bar = |y: usize, x0: usize, x1: usize| -> bool {
        let row = &img.px[y * w + x0..y * w + x1];
        let bright = row.iter().filter(|&&p| p > BAR_LUMA).count();
        bright <= (row.len() / 100).max(1)
    };
    let col_is_bar = |x: usize, y0: usize, y1: usize| -> bool {
        let bright = (y0..y1).filter(|&y| img.px[y * w + x] > BAR_LUMA).count();
        bright <= ((y1 - y0) / 100).max(1)
    };

    let mut top = 0;
    while top < h && row_is_bar(top, 0, w) { top += 1; }
    let mut bottom = h;
    while bottom > top && row_is_bar(bottom - 1, 0, w) { bottom -= 1; }
    if bottom <= top || (bottom - top) * 2 < h { return Rect::FULL; }

    let mut left = 0;
    while left < w && col_is_bar(left, top, bottom) { left += 1; }
    let mut right = w;
    while right > left && col_is_bar(right - 1, top, bottom) { right -= 1; }
    if right <= left || (right - left) * 2 < w { return Rect::FULL; }

    snap_rect(Rect {
        x: left as f64 / w as f64,
        y: top as f64 / h as f64,
        w: (right - left) as f64 / w as f64,
        h: (bottom - top) as f64 / h as f64,
    })
}

/// Edges within 1.5% of the frame border are snapped to it (ignores sliver bars).
fn snap_rect(r: Rect) -> Rect {
    const SNAP: f64 = 0.015;
    let snap = |lo: f64, len: f64| -> (f64, f64) {
        let hi = lo + len;
        let lo = if lo < SNAP { 0.0 } else { lo };
        let hi = if hi > 1.0 - SNAP { 1.0 } else { hi };
        (lo, hi - lo)
    };
    let (x, w) = snap(r.x, r.w);
    let (y, h) = snap(r.y, r.h);
    Rect { x, y, w, h }
}

/// Area-averaging resample of `rect` (fractions of the source) to `dw`x`dh`.
pub fn area_resample(src: &[u8], sw: usize, sh: usize, rect: Rect, dw: usize, dh: usize) -> Vec<f32> {
    let mut out = vec![0f32; dw * dh];
    let rx = rect.x * sw as f64;
    let ry = rect.y * sh as f64;
    let cw = rect.w * sw as f64 / dw as f64;
    let ch = rect.h * sh as f64 / dh as f64;
    for j in 0..dh {
        let y0 = ry + ch * j as f64;
        let y1 = y0 + ch;
        for i in 0..dw {
            let x0 = rx + cw * i as f64;
            let x1 = x0 + cw;
            let mut sum = 0.0f64;
            let mut wsum = 0.0f64;
            let (iy0, iy1) = (y0.floor().max(0.0) as usize, (y1.ceil() as usize).min(sh));
            let (ix0, ix1) = (x0.floor().max(0.0) as usize, (x1.ceil() as usize).min(sw));
            for y in iy0..iy1 {
                let wy = (y1.min((y + 1) as f64) - y0.max(y as f64)).max(0.0);
                for x in ix0..ix1 {
                    let wx = (x1.min((x + 1) as f64) - x0.max(x as f64)).max(0.0);
                    let wgt = wx * wy;
                    sum += src[y * sw + x] as f64 * wgt;
                    wsum += wgt;
                }
            }
            out[j * dw + i] = if wsum > 0.0 { (sum / wsum) as f32 } else { 0.0 };
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Descriptors
// ---------------------------------------------------------------------------

/// Turns a `CELLS`-long luma thumbnail into a quantized, zero-mean, unit-norm rank
/// vector. Flat thumbnails produce an all-zero vector, which correlates with nothing.
fn describe_into(v: &[f32], out: &mut [i16]) {
    debug_assert_eq!(v.len(), CELLS);
    out.fill(0);
    let n = v.len() as f32;
    let mean = v.iter().sum::<f32>() / n;
    let var = v.iter().map(|x| (x - mean) * (x - mean)).sum::<f32>() / n;
    if var.sqrt() < MIN_STD_DEV { return; }

    let mut order: Vec<u16> = (0..v.len() as u16).collect();
    order.sort_unstable_by(|&a, &b| v[a as usize].partial_cmp(&v[b as usize]).unwrap_or(std::cmp::Ordering::Equal));

    // Average ranks across ties.
    let mut ranks = vec![0f32; v.len()];
    let mut i = 0;
    while i < order.len() {
        let mut j = i + 1;
        while j < order.len() && v[order[j] as usize] == v[order[i] as usize] { j += 1; }
        let avg = (i + j - 1) as f32 / 2.0;
        for k in i..j { ranks[order[k] as usize] = avg; }
        i = j;
    }

    let rmean = (n - 1.0) / 2.0;
    let norm = ranks.iter().map(|r| (r - rmean) * (r - rmean)).sum::<f32>().sqrt();
    if norm < 1e-3 { return; }
    for (o, r) in out.iter_mut().zip(&ranks) {
        *o = ((r - rmean) / norm * DESC_SCALE).round() as i16;
    }
}

pub fn describe(v: &[f32]) -> Vec<i16> {
    let mut out = vec![0i16; CELLS];
    describe_into(v, &mut out);
    out
}

/// Correlation of two descriptors, in -1..1 (0 if either is flat).
fn correlation(a: &[i16], b: &[i16]) -> f32 {
    let s: i32 = a.iter().zip(b).map(|(&x, &y)| x as i32 * y as i32).sum();
    s as f32 / (DESC_SCALE * DESC_SCALE)
}

// ---------------------------------------------------------------------------
// Stills
// ---------------------------------------------------------------------------

/// A reference still reduced to its picture area (bars removed), stored small.
pub struct StillImage {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

pub struct StillSet {
    full: Vec<i16>,
    /// The still center-cropped to the video's aspect ratio, if the two differ.
    cropped: Option<Vec<i16>>,
}

impl StillImage {
    pub fn from_gray(img: &GrayImage) -> Option<Self> {
        let rect = detect_content_rect(img);
        let ar = (rect.w * img.w as f64) / (rect.h * img.h as f64);
        if !ar.is_finite() || ar <= 0.0 { return None; }
        let h = STILL_STORE_HEIGHT;
        let w = ((h as f64 * ar).round() as usize).clamp(16, 512);
        let px = area_resample(&img.px, img.w, img.h, rect, w, h)
            .into_iter().map(|v| v.round().clamp(0.0, 255.0) as u8).collect();
        Some(StillImage { w, h, px })
    }

    pub fn ar(&self) -> f64 {
        self.w as f64 / self.h as f64
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![b'M', STILL_FORMAT_VERSION];
        out.extend_from_slice(&(self.w as u16).to_le_bytes());
        out.extend_from_slice(&(self.h as u16).to_le_bytes());
        out.extend_from_slice(&self.px);
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < 6 || data[0] != b'M' || data[1] != STILL_FORMAT_VERSION { return None; }
        let w = u16::from_le_bytes([data[2], data[3]]) as usize;
        let h = u16::from_le_bytes([data[4], data[5]]) as usize;
        if w == 0 || h == 0 || data.len() != 6 + w * h { return None; }
        Some(StillImage { w, h, px: data[6..].to_vec() })
    }

    fn thumbnail(&self, crop: Rect) -> Vec<i16> {
        let grid = area_resample(&self.px, self.w, self.h, crop, GRID, GRID);
        describe(&grid)
    }

    /// Descriptors to compare against a video whose picture area has `video_ar`.
    pub fn descriptors(&self, video_ar: f64) -> StillSet {
        let full = self.thumbnail(Rect::FULL);
        let cropped = ars_differ(self.ar(), video_ar)
            .then(|| self.thumbnail(center_crop_to_ar(Rect::FULL, self.ar(), video_ar)));
        StillSet { full, cropped }
    }
}

/// Downloads a still and reduces it to a `StillImage`.
pub fn load_still(url: &str) -> Option<StillImage> {
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-i"]).arg(url)
        .args(["-vf", "format=gray", "-frames:v", "1", "-f", "image2pipe", "-c:v", "pgm", "-"])
        .output().ok()?;
    if !output.status.success() { return None; }
    StillImage::from_gray(&parse_pgm(&output.stdout)?)
}

// ---------------------------------------------------------------------------
// Video
// ---------------------------------------------------------------------------

/// How to turn decoded video into the picture the viewer sees.
pub struct VideoGeometry {
    /// Size after applying the sample aspect ratio (square pixels).
    pub display_w: u32,
    pub display_h: u32,
    /// Picture area within the display frame (letterbox/pillarbox removed).
    pub content: Rect,
}

impl VideoGeometry {
    pub fn content_ar(&self) -> f64 {
        (self.content.w * self.display_w as f64) / (self.content.h * self.display_h as f64)
    }
}

pub fn probe_duration_secs(path: &Path) -> Option<f64> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"])
        .arg(path).output().ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// Detects letterbox/pillarbox bars by running ffmpeg's cropdetect over short
/// samples spread through the file and taking the union of what they find (so a
/// dark scene can't make the picture area look smaller than it is).
pub fn detect_video_content(path: &Path, duration_secs: Option<f64>, dar: f64) -> Rect {
    let sh = 360u32;
    let sw = ((sh as f64 * dar / 2.0).round() as u32 * 2).max(2);
    let points: Vec<f64> = match duration_secs {
        Some(d) if d > 60.0 => [0.1, 0.3, 0.5, 0.7, 0.9].iter().map(|f| f * d).collect(),
        _ => vec![0.0],
    };

    let (mut x0, mut y0, mut x1, mut y1) = (1.0f64, 1.0f64, 0.0f64, 0.0f64);
    let mut found = false;
    for t in points {
        let vf = format!("fps=4,scale={}:{},cropdetect=limit=24:round=2:reset=0", sw, sh);
        let Ok(out) = Command::new("ffmpeg")
            .args(["-v", "info", "-nostdin", "-ss", &format!("{:.2}", t), "-t", "6", "-i"]).arg(path)
            .args(["-an", "-sn", "-map", "0:v:0", "-vf", &vf, "-f", "null", "-"])
            .output() else { continue };
        let log = String::from_utf8_lossy(&out.stderr);
        // cropdetect with reset=0 reports the running bounding box; the last line wins.
        let Some(spec) = log.lines().rev()
            .filter_map(|l| l.split("crop=").nth(1))
            .map(|s| s.split_whitespace().next().unwrap_or("").to_string())
            .next() else { continue };
        let nums: Vec<f64> = spec.split(':').filter_map(|n| n.parse().ok()).collect();
        if nums.len() != 4 || nums[0] <= 0.0 || nums[1] <= 0.0 { continue; }
        found = true;
        x0 = x0.min(nums[2] / sw as f64);
        y0 = y0.min(nums[3] / sh as f64);
        x1 = x1.max((nums[2] + nums[0]) / sw as f64);
        y1 = y1.max((nums[3] + nums[1]) / sh as f64);
    }

    if !found || x1 <= x0 || y1 <= y0 { return Rect::FULL; }
    let r = snap_rect(Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 });
    if r.w < 0.5 || r.h < 0.5 { Rect::FULL } else { r }
}

/// How the first extraction attempt decodes the video.
pub enum Decode<'a> {
    Software,
    /// NVDEC, with an optional explicit cuvid decoder name.
    Cuda(Option<&'a str>),
}

#[derive(Clone, Copy, PartialEq)]
enum Sampling {
    /// One thumbnail every 0.1s.
    Dense,
    /// One thumbnail every 1/30s, for short refinement windows. A 10fps grid can land
    /// up to 50ms from a still's exact frame, which costs a lot of correlation in fast
    /// motion; windows are short, so the extra thumbnails are cheap.
    Fine,
    /// One thumbnail per keyframe (software decode of I-frames only; cheap).
    Keyframes,
}

struct Extracted {
    raw: Vec<u8>,
    /// Seconds from the start of the video, one per thumbnail set.
    times: Vec<f64>,
    variants: usize,
}

fn run_extract(
    path: &Path,
    geom: &VideoGeometry,
    alt_ar: Option<f64>,
    decode: &Decode,
    seek: Option<(f64, f64)>,
    sampling: Sampling,
    on_progress: &dyn Fn(String),
) -> Result<Extracted, String> {
    let c = geom.content;
    let crop = |r: Rect| format!(
        "crop=w=iw*{:.6}:h=ih*{:.6}:x=iw*{:.6}:y=ih*{:.6},scale={}:{}:flags=area",
        r.w, r.h, r.x, r.y, GRID, GRID
    );

    // Everything after the first filters is identical for every mode and decoder, so
    // all of them produce the same thumbnails.
    let cuda = matches!(decode, Decode::Cuda(_)) && sampling == Sampling::Dense;
    let head = match sampling {
        Sampling::Dense | Sampling::Fine => format!(
            "[0:v:0]setpts=PTS-STARTPTS,fps={},{}format=gray,scale={}:{}:flags=bicubic,setsar=1",
            if sampling == Sampling::Fine { 30 } else { 10 },
            if cuda { "hwdownload,format=nv12|p010le," } else { "" }, geom.display_w, geom.display_h),
        Sampling::Keyframes => format!(
            "[0:v:0]showinfo,format=gray,scale={}:{}:flags=bicubic,setsar=1", geom.display_w, geom.display_h),
    };
    let alt = alt_ar.filter(|&ar| ars_differ(ar, geom.content_ar()));
    let (graph, variants) = match alt {
        Some(ar) => (
            format!("{},split=2[a][b];[a]{}[f];[b]{}[c];[f][c]vstack[out]",
                head, crop(c), crop(center_crop_to_ar(c, geom.content_ar(), ar))),
            2,
        ),
        None => (format!("{},{}[out]", head, crop(c)), 1),
    };

    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-v", if sampling == Sampling::Keyframes { "info" } else { "error" }, "-nostdin"]);
    match (sampling, decode) {
        (Sampling::Dense, Decode::Cuda(decoder)) => {
            cmd.args(["-hwaccel", "cuda"]);
            if let Some(d) = decoder { cmd.args(["-c:v", d]); }
            cmd.args(["-hwaccel_output_format", "cuda"]);
        }
        (Sampling::Dense, Decode::Software) => { cmd.args(["-hwaccel", "auto"]); }
        (Sampling::Fine, _) => {}
        (Sampling::Keyframes, _) => { cmd.args(["-skip_frame", "nokey"]); }
    }
    if let Some((start, len)) = seek {
        cmd.args(["-ss", &format!("{:.3}", start), "-t", &format!("{:.3}", len)]);
    }
    cmd.arg("-i").arg(path)
        .args(["-filter_complex", &graph, "-map", "[out]", "-an", "-sn", "-dn", "-pix_fmt", "gray"]);
    if sampling == Sampling::Keyframes {
        cmd.args(["-fps_mode", "passthrough"]);
    }
    let mut child = cmd
        .args(["-f", "rawvideo", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to spawn ffmpeg: {}", e))?;

    let mut stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let stderr_handle = thread::spawn(move || {
        let mut s = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut s);
        s
    });

    let stride = CELLS * variants;
    let mut raw: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; stride];
    let mut frames = 0usize;
    while stdout.read_exact(&mut buf).is_ok() {
        raw.extend_from_slice(&buf);
        frames += 1;
        if sampling == Sampling::Dense && seek.is_none() && frames % 500 == 0 {
            on_progress(format!("Match Scan: Extracted {} frames ({:.2}s)...", frames, frames as f64 * 0.1));
        }
    }
    let _ = child.wait();
    let log = stderr_handle.join().unwrap_or_default();

    if frames == 0 {
        return Err(log);
    }

    let base = seek.map_or(0.0, |(start, _)| start);
    let times: Vec<f64> = match sampling {
        Sampling::Dense => (0..frames).map(|i| base + i as f64 * 0.1).collect(),
        Sampling::Fine => (0..frames).map(|i| base + i as f64 / 30.0).collect(),
        Sampling::Keyframes => {
            // showinfo logs each decoded frame's timestamp, in order.
            let t: Vec<f64> = log.lines()
                .filter_map(|l| l.split("pts_time:").nth(1))
                .filter_map(|r| r.split_whitespace().next()?.parse::<f64>().ok())
                .map(|t| base + t)
                .collect();
            if t.len() != frames {
                return Err(format!("keyframe timestamps ({}) do not match frames ({})", t.len(), frames));
            }
            t
        }
    };
    Ok(Extracted { raw, times, variants })
}

/// Extracts one thumbnail per 0.1s over the whole file. Returns the raw frames and
/// the number of thumbnails per frame (2 when `alt_ar` is given and differs: the full
/// picture area stacked above a copy center-cropped to `alt_ar`).
///
/// The same filter chain is used for software and CUDA decoding (CUDA only changes
/// how frames are decoded and downloaded), so both produce identical thumbnails.
pub fn extract_frames(
    path: &Path,
    geom: &VideoGeometry,
    alt_ar: Option<f64>,
    decode: Decode,
    on_progress: &dyn Fn(String),
) -> Result<(Vec<u8>, usize), String> {
    run_extract(path, geom, alt_ar, &decode, None, Sampling::Dense, on_progress).map(|e| (e.raw, e.variants))
}

/// Descriptors for every extracted frame.
pub struct FrameSet {
    full: Vec<i16>,
    /// Frames center-cropped to the still aspect ratio; empty when unused.
    cropped: Vec<i16>,
    count: usize,
}

impl FrameSet {
    pub fn len(&self) -> usize { self.count }

    pub fn from_raw(raw: &[u8], variants: usize) -> FrameSet {
        let stride = CELLS * variants;
        let count = raw.len() / stride;
        let build = |offset: usize| -> Vec<i16> {
            let mut out = vec![0i16; count * CELLS];
            out.par_chunks_mut(CELLS).enumerate().for_each(|(i, dst)| {
                let src = &raw[i * stride + offset..i * stride + offset + CELLS];
                let v: Vec<f32> = src.iter().map(|&b| b as f32).collect();
                describe_into(&v, dst);
            });
            out
        };
        FrameSet {
            full: build(0),
            cropped: if variants == 2 { build(CELLS) } else { Vec::new() },
            count,
        }
    }
}

pub struct Best {
    pub score: f32,
    pub frame: usize,
}

/// Correlation of the still with every frame, trying every plausible pairing of
/// full / aspect-cropped versions of each side.
pub fn frame_scores(still: &StillSet, video: &FrameSet) -> Vec<f32> {
    (0..video.count).into_par_iter().map(|i| {
        let range = i * CELLS..(i + 1) * CELLS;
        let full = &video.full[range.clone()];
        let mut s = correlation(&still.full, full);
        if !video.cropped.is_empty() {
            s = s.max(correlation(&still.full, &video.cropped[range]));
        }
        if let Some(sc) = &still.cropped {
            s = s.max(correlation(sc, full));
        }
        s
    }).collect()
}

/// Index of the best score. Within a static shot many frames score the same to within
/// noise, so take the earliest one within a hair of the maximum: that is the start of
/// the shot, and it doesn't depend on which refinement window happened to be decoded.
fn argmax(scores: &[f32]) -> (f32, usize) {
    const TIE: f32 = 0.002;
    let max = scores.iter().copied().fold(f32::MIN, f32::max);
    let idx = scores.iter().position(|&s| s >= max - TIE).unwrap_or(0);
    (scores.get(idx).copied().unwrap_or(max), idx)
}

/// Finds the frame that best matches the still.
pub fn best_match(still: &StillSet, video: &FrameSet) -> Best {
    let (score, frame) = argmax(&frame_scores(still, video));
    Best { score, frame }
}

/// Correlation at or above which a match is trusted enough to seek to.
pub const CONFIRM_CORRELATION: f32 = 0.75;

// ---------------------------------------------------------------------------
// Fast two-stage scan
// ---------------------------------------------------------------------------

/// Stills whose best keyframe correlation is below this are not worth refining.
const REFINE_FLOOR: f32 = 0.3;
/// Number of stills (best coarse scores first) that get a dense refinement.
const REFINE_STILLS: usize = 5;
/// Candidate regions per refined still.
const REFINE_PEAKS: usize = 12;
/// Candidate regions closer than this (seconds) count as the same region.
const PEAK_SEPARATION: f64 = 4.0;
/// Dense refinement covers this many seconds either side of a candidate keyframe.
/// Keyframes are typically 0.5-1s apart, so the true frame is nearby.
const REFINE_RADIUS: f64 = 3.0;

struct Sampled {
    times: Vec<f64>,
    frames: FrameSet,
}

fn merge_samples(parts: Vec<Extracted>) -> Option<Sampled> {
    let variants = parts.first()?.variants;
    let stride = CELLS * variants;
    let mut items: Vec<(f64, &[u8])> = parts.iter()
        .flat_map(|p| p.times.iter().copied().zip(p.raw.chunks_exact(stride)))
        .collect();
    if items.is_empty() { return None; }
    items.sort_by(|a, b| a.0.total_cmp(&b.0));
    items.dedup_by(|a, b| (a.0 - b.0).abs() < 0.005);
    let times: Vec<f64> = items.iter().map(|i| i.0).collect();
    let mut raw = Vec::with_capacity(items.len() * stride);
    for (_, chunk) in &items { raw.extend_from_slice(chunk); }
    Some(Sampled { times, frames: FrameSet::from_raw(&raw, variants) })
}

fn top_peaks(scores: &[f32], times: &[f64], k: usize) -> Vec<f64> {
    let mut idx: Vec<usize> = (0..scores.len()).collect();
    idx.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]));
    let mut peaks: Vec<f64> = Vec::new();
    for i in idx {
        if peaks.len() >= k || scores[i] < REFINE_FLOOR { break; }
        if peaks.iter().all(|&p| (p - times[i]).abs() >= PEAK_SEPARATION) {
            peaks.push(times[i]);
        }
    }
    peaks
}

/// Two-stage scan that avoids decoding most of the file.
///
/// 1. Decode only the keyframes (about one per second), in parallel across the file,
///    and score every still against them.
/// 2. For the most promising stills, decode the neighborhoods of their best keyframes
///    at 10fps and find the exact frame.
///
/// Returns, per still, (correlation, seconds from start of video), or None if the
/// fast path could not run (the caller should fall back to a full scan).
pub fn scan_fast(
    path: &Path,
    geom: &VideoGeometry,
    stills: &[&StillImage],
    alt_ar: f64,
    duration: f64,
    on_progress: &dyn Fn(String),
) -> Option<Vec<(f32, f64)>> {
    let video_ar = geom.content_ar();
    let alt = Some(alt_ar);

    // Stage 1: keyframes, one segment per core.
    let segments = rayon::current_num_threads().min((duration / 30.0) as usize).max(1);
    let seg_len = duration / segments as f64;
    on_progress(format!("Match Scan: Scanning keyframes ({} parallel segments)...", segments));
    let parts: Vec<Extracted> = (0..segments).into_par_iter().filter_map(|i| {
        run_extract(path, geom, alt, &Decode::Software, Some((i as f64 * seg_len, seg_len)), Sampling::Keyframes, &|_| {}).ok()
    }).collect();
    if parts.len() != segments {
        on_progress(format!("Match Scan: Keyframe scan failed on {} of {} segments", segments - parts.len(), segments));
        return None;
    }
    let coarse = merge_samples(parts)?;
    on_progress(format!("Match Scan: {} keyframes", coarse.times.len()));

    let sets: Vec<StillSet> = stills.iter().map(|s| s.descriptors(video_ar)).collect();
    let coarse_scores: Vec<Vec<f32>> = sets.iter().map(|s| frame_scores(s, &coarse.frames)).collect();
    let mut results: Vec<(f32, f64)> = coarse_scores.iter()
        .map(|sc| { let (s, i) = argmax(sc); (s, coarse.times[i]) })
        .collect();

    // Stage 2: refine the most promising stills.
    let mut order: Vec<usize> = (0..stills.len()).collect();
    order.sort_by(|&a, &b| results[b].0.total_cmp(&results[a].0));
    let chosen: Vec<usize> = order.into_iter().filter(|&i| results[i].0 >= REFINE_FLOOR).take(REFINE_STILLS).collect();
    let mut windows: Vec<(f64, f64)> = chosen.iter()
        .flat_map(|&i| top_peaks(&coarse_scores[i], &coarse.times, REFINE_PEAKS))
        .map(|t| ((t - REFINE_RADIUS).max(0.0), (t + REFINE_RADIUS).min(duration)))
        .collect();
    windows.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for w in windows {
        match merged.last_mut() {
            Some(last) if w.0 <= last.1 => last.1 = last.1.max(w.1),
            _ => merged.push(w),
        }
    }
    if merged.is_empty() { return Some(results); }

    let total: f64 = merged.iter().map(|w| w.1 - w.0).sum();
    on_progress(format!("Match Scan: Refining {} candidate regions ({:.0}s of video)...", merged.len(), total));
    let parts: Vec<Extracted> = merged.par_iter().filter_map(|&(start, end)| {
        run_extract(path, geom, alt, &Decode::Software, Some((start, end - start)), Sampling::Fine, &|_| {}).ok()
    }).collect();
    let Some(dense) = merge_samples(parts) else { return Some(results); };
    for &i in &chosen {
        // The 10fps grid in a window has a different phase than the keyframes, so on a
        // very short shot it can miss a frame a keyframe hit exactly. Never do worse
        // than stage 1.
        let (s, f) = argmax(&frame_scores(&sets[i], &dense.frames));
        if s > results[i].0 {
            results[i] = (s, dense.times[f]);
        }
    }
    Some(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic smooth-ish test picture with some structure.
    fn picture(w: usize, h: usize, seed: u32) -> GrayImage {
        let mut px = vec![0u8; w * h];
        let f = |s: u32, k: f64| ((s as f64 * 12.9898 + k * 78.233).sin() * 43758.5453).fract().abs();
        let blobs: Vec<(f64, f64, f64, f64)> = (0..8).map(|k| {
            (f(seed, k as f64 * 4.0) * w as f64, f(seed, k as f64 * 4.0 + 1.0) * h as f64,
             (0.08 + f(seed, k as f64 * 4.0 + 2.0) * 0.2) * w as f64, f(seed, k as f64 * 4.0 + 3.0) * 200.0 + 30.0)
        }).collect();
        for y in 0..h {
            for x in 0..w {
                let mut v = 20.0;
                for &(bx, by, r, a) in &blobs {
                    let d2 = (x as f64 - bx).powi(2) + (y as f64 - by).powi(2);
                    v += a * (-d2 / (2.0 * r * r)).exp() * 0.6;
                }
                px[y * w + x] = v.clamp(0.0, 255.0) as u8;
            }
        }
        GrayImage { w, h, px }
    }

    fn still_set(img: &GrayImage, video_ar: f64) -> StillSet {
        StillImage::from_gray(img).unwrap().descriptors(video_ar)
    }

    fn frame_set(imgs: &[GrayImage]) -> FrameSet {
        let mut raw = Vec::new();
        for img in imgs {
            let g = area_resample(&img.px, img.w, img.h, Rect::FULL, GRID, GRID);
            raw.extend(g.iter().map(|v| v.round() as u8));
        }
        FrameSet::from_raw(&raw, 1)
    }

    #[test]
    fn identical_image_correlates_fully() {
        let a = picture(160, 90, 1);
        let best = best_match(&still_set(&a, 160.0 / 90.0), &frame_set(&[picture(160, 90, 2), picture(160, 90, 1)]));
        assert_eq!(best.frame, 1);
        assert!(best.score > 0.98, "score {}", best.score);
    }

    #[test]
    fn invariant_to_tone_curve() {
        let a = picture(160, 90, 1);
        let graded = GrayImage {
            w: a.w, h: a.h,
            px: a.px.iter().map(|&p| (255.0 * (p as f64 / 255.0).powf(0.6) * 0.8 + 20.0).min(255.0) as u8).collect(),
        };
        let best = best_match(&still_set(&a, 160.0 / 90.0), &frame_set(&[picture(160, 90, 5), graded, picture(160, 90, 9)]));
        assert_eq!(best.frame, 1);
        assert!(best.score > 0.95, "score {}", best.score);
    }

    #[test]
    fn unrelated_images_score_low() {
        let best = best_match(&still_set(&picture(160, 90, 1), 160.0 / 90.0), &frame_set(&[picture(160, 90, 77)]));
        assert!(best.score < 0.6, "score {}", best.score);
    }

    #[test]
    fn letterbox_is_removed() {
        let a = picture(160, 90, 3);
        let mut boxed = GrayImage { w: 160, h: 120, px: vec![16u8; 160 * 120] };
        boxed.px[15 * 160..105 * 160].copy_from_slice(&a.px);
        let r = detect_content_rect(&boxed);
        assert!((r.y - 0.125).abs() < 0.01 && (r.h - 0.75).abs() < 0.01, "{:?}", r);
        assert_eq!((r.x, r.w), (0.0, 1.0));

        let best = best_match(&still_set(&boxed, 160.0 / 90.0), &frame_set(&[picture(160, 90, 4), a]));
        assert_eq!(best.frame, 1);
        assert!(best.score > 0.95, "score {}", best.score);
    }

    #[test]
    fn dark_scene_is_not_mistaken_for_bars() {
        let dark = GrayImage { w: 100, h: 100, px: vec![20u8; 10000] };
        assert_eq!(detect_content_rect(&dark), Rect::FULL);
    }

    #[test]
    fn still_is_slice_of_taller_video_frame() {
        // 4:3 video frame; the still is its center 16:9 band.
        let video = picture(160, 120, 6);
        let band: Vec<u8> = video.px[15 * 160..105 * 160].to_vec();
        let still = GrayImage { w: 160, h: 90, px: band };
        let video_ar = 4.0 / 3.0;
        let best = best_match(&still_set(&still, video_ar), &frame_set(&[picture(160, 120, 8), video]));
        assert_eq!(best.frame, 1);
        assert!(best.score > 0.95, "score {}", best.score);
    }

    #[test]
    fn video_is_slice_of_wider_still() {
        // 16:9 still; the video is a 4:3 pan-and-scan of its center.
        let still = picture(160, 90, 11);
        let mut crop = Vec::new();
        for y in 0..90 { crop.extend_from_slice(&still.px[y * 160 + 20..y * 160 + 140]); }
        let video = GrayImage { w: 120, h: 90, px: crop };
        let best = best_match(&still_set(&still, 4.0 / 3.0), &frame_set(&[picture(120, 90, 12), video]));
        assert_eq!(best.frame, 1);
        assert!(best.score > 0.95, "score {}", best.score);
    }

    #[test]
    fn flat_frames_match_nothing() {
        let flat = GrayImage { w: 160, h: 90, px: vec![128u8; 160 * 90] };
        let best = best_match(&still_set(&picture(160, 90, 1), 160.0 / 90.0), &frame_set(&[flat]));
        assert_eq!(best.score, 0.0);
    }

    #[test]
    fn still_roundtrip() {
        let s = StillImage::from_gray(&picture(160, 90, 1)).unwrap();
        let d = StillImage::decode(&s.encode()).unwrap();
        assert_eq!((d.w, d.h, d.px), (s.w, s.h, s.px));
        assert!(StillImage::decode(&[0u8; 3072]).is_none());
    }

    #[test]
    fn pgm_parses() {
        let mut data = b"P5\n3 2\n255\n".to_vec();
        data.extend_from_slice(&[1, 2, 3, 4, 5, 6]);
        let img = parse_pgm(&data).unwrap();
        assert_eq!((img.w, img.h, img.px.len()), (3, 2, 6));
    }

    /// End-to-end check against a real file:
    ///   MATCHSCAN_VIDEO=/path/to/video.mkv MATCHSCAN_T=300 cargo test e2e -- --ignored --nocapture
    /// Builds stills from the frame at T seconds with several framings/gradings and
    /// verifies the pipeline finds T (+/- 0.5s) for each.
    #[test]
    #[ignore]
    fn e2e_real_video() {
        let video = std::env::var("MATCHSCAN_VIDEO").expect("MATCHSCAN_VIDEO");
        let t: f64 = std::env::var("MATCHSCAN_T").ok().and_then(|v| v.parse().ok()).unwrap_or(300.0);
        let path = Path::new(&video);
        let dir = std::env::temp_dir().join(format!("matchscan_e2e_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // Probe display geometry the same way match_scan does.
        let probe = Command::new("ffprobe").args(["-v", "error", "-select_streams", "v:0",
            "-show_entries", "stream=width,height,display_aspect_ratio", "-of", "csv=p=0:s=,"]).arg(path).output().unwrap();
        let line = String::from_utf8_lossy(&probe.stdout).trim().to_string();
        let f: Vec<&str> = line.split(',').collect();
        let (vw, vh): (u32, u32) = (f[0].parse().unwrap(), f[1].parse().unwrap());
        let dar = f.get(2).and_then(|d| d.split_once(':')).and_then(|(a, b)| Some(a.parse::<f64>().ok()? / b.parse::<f64>().ok()?))
            .unwrap_or(vw as f64 / vh as f64);
        let dh = vh & !1;
        let dw = ((dh as f64 * dar / 2.0).round() as u32 * 2).max(2);
        println!("video {}x{} dar {:.3} display {}x{}", vw, vh, dar, dw, dh);

        let make = |name: &str, vf: &str| -> String {
            let out = dir.join(name);
            let st = Command::new("ffmpeg").args(["-v", "error", "-y", "-ss", &t.to_string(), "-i"]).arg(path)
                .args(["-frames:v", "1", "-vf", &format!("scale={}:{},setsar=1,{}", dw, dh, vf)]).arg(&out).status().unwrap();
            assert!(st.success());
            out.to_string_lossy().into_owned()
        };
        let stills = [
            ("same framing", make("a.jpg", "null")),
            ("16:9 band", make("b.jpg", "crop=iw:iw*9/16")),
            ("16:9 band + gamma/tint/contrast", make("c.jpg", "crop=iw:iw*9/16,eq=gamma=1.6:contrast=0.8:brightness=0.08,colorchannelmixer=rr=1.2:gg=0.9:bb=0.7")),
            ("letterboxed 16:9 + hue shift", make("d.jpg", "crop=iw:iw*9/16,pad=iw:ih*1.5:0:(oh-ih)/2:black,hue=h=60:s=1.5")),
            ("cropped to 4:3 center, desaturated", make("e.jpg", "crop=ih*4/3:ih,hue=s=0.2")),
        ];

        let loaded: Vec<(&str, StillImage)> = stills.iter().map(|(n, p)| (*n, load_still(p).expect("load still"))).collect();
        let ref_ar = loaded[1].1.ar();
        let content = detect_video_content(path, probe_duration_secs(path), dar);
        let geom = VideoGeometry { display_w: dw, display_h: dh, content };
        println!("content {:?} ar {:.3}; ref still ar {:.3}", content, geom.content_ar(), ref_ar);

        let decode = if std::env::var("MATCHSCAN_CUDA").is_ok() { Decode::Cuda(Some("mpeg2_cuvid")) } else { Decode::Software };
        let started = std::time::Instant::now();
        let (raw, variants) = extract_frames(path, &geom, Some(ref_ar), decode, &|m| println!("{}", m)).expect("extract");
        println!("extracted in {:?}", started.elapsed());
        let frames = FrameSet::from_raw(&raw, variants);

        {
            let sc = frame_scores(&loaded[1].1.descriptors(geom.content_ar()), &frames);
            let c = (t * 10.0) as usize;
            println!("dense scores for '16:9 band' around {}s: {:?}", t, (c.saturating_sub(3)..c + 12).map(|i| (i as f64 / 10.0, (sc[i] * 10000.0).round() / 10000.0)).collect::<Vec<_>>());
        }
        let mut failures = 0;
        for (name, still) in &loaded {
            let b = best_match(&still.descriptors(geom.content_ar()), &frames);
            let at = b.frame as f64 * 0.1;
            // A still whose aspect ratio matches neither the video nor the show's usual
            // still ratio has no framing hypothesis to be matched under (by design).
            let unsupported = ars_differ(still.ar(), ref_ar) && ars_differ(still.ar(), geom.content_ar());
            let ok = unsupported || (at - t).abs() <= 0.5;
            println!("{:40} still ar {:.2} -> frame at {:.1}s corr {:.3} {}", name, still.ar(), at, b.score, if ok { "OK" } else { "WRONG" });
            if !ok { failures += 1; }
            // Best score anywhere outside +/-3s of the true position: the false-positive floor.
            let sd = still.descriptors(geom.content_ar());
            let runner_up = (0..frames.len()).filter(|&i| (i as f64 * 0.1 - t).abs() > 3.0).map(|i| {
                let r = i * CELLS..(i + 1) * CELLS;
                let mut s = correlation(&sd.full, &frames.full[r.clone()]);
                if !frames.cropped.is_empty() { s = s.max(correlation(&sd.full, &frames.cropped[r.clone()])); }
                if let Some(c) = &sd.cropped { s = s.max(correlation(c, &frames.full[r])); }
                s
            }).fold(f32::MIN, f32::max);
            println!("{:40} best wrong-frame corr {:.3}", "", runner_up);
        }
        // Fast two-stage scan must agree with the full scan.
        let duration = probe_duration_secs(path).unwrap();
        let refs: Vec<&StillImage> = loaded.iter().map(|(_, s)| s).collect();
        let started = std::time::Instant::now();
        let fast = scan_fast(path, &geom, &refs, ref_ar, duration, &|m| println!("{}", m)).expect("fast scan");
        println!("fast scan in {:?}", started.elapsed());
        for ((name, still), (score, at)) in loaded.iter().zip(&fast) {
            let unsupported = ars_differ(still.ar(), ref_ar) && ars_differ(still.ar(), geom.content_ar());
            let ok = unsupported || (at - t).abs() <= 0.5;
            println!("FAST {:40} -> {:.2}s corr {:.3} {}", name, at, score, if ok { "OK" } else { "WRONG" });
            if !ok { failures += 1; }
        }
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(failures, 0);
    }
}
