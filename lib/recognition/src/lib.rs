//! Tells what is in a picture: the 80 kinds of object of the COCO data set
//! (people, cars, dogs...), each with how sure it is.
//!
//! The model is YOLOX-nano (Apache-2.0, <https://github.com/Megvii-BaseDetection/YOLOX>),
//! run on the CPU by [tract](https://github.com/sonos/tract), in Rust: no
//! native library is needed. It is not in the repository: [`fetch`]
//! downloads it once.

mod labels;

use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tract_onnx::prelude::*;

pub use labels::COCO;

/// Where the model is downloaded from.
pub const MODEL_URL: &str =
    "https://github.com/Megvii-BaseDetection/YOLOX/releases/download/0.1.1rc0/yolox_nano.onnx";
/// The SHA-256 of the file at [`MODEL_URL`]: anything else is refused.
pub const MODEL_SHA256: &str = "c789161ed43c8269fcd4e67c67eeeb4e80c622da2eb296a20bc6007bd18a0b7d";
/// The side of the square picture the model looks at.
const SIZE: usize = 416;
/// The cells the model divides the picture in, for each of its three scales.
const STRIDES: [usize; 3] = [8, 16, 32];
/// The grey the picture is padded with to make it square, as in YOLOX.
const PAD: f32 = 114.0;

/// A kind of object seen, with how sure the model is (0 to 1).
#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    pub label: &'static str,
    pub score: f32,
}

/// The loaded model, ready to look at pictures.
pub struct Model {
    plan: Arc<TypedRunnableModel>,
}

impl Model {
    /// Loads the model from the ONNX file at `path`.
    pub fn load(path: impl AsRef<Path>) -> Result<Model, String> {
        let path = path.as_ref();
        let err = |e: TractError| format!("recognition: {}: {e}", path.display());
        let plan = tract_onnx::onnx()
            .model_for_path(path)
            .map_err(err)?
            .with_input_fact(0, f32::fact([1, 3, SIZE, SIZE]).into())
            .map_err(err)?
            .into_optimized()
            .map_err(err)?
            .into_runnable()
            .map_err(err)?;
        Ok(Model { plan })
    }

    /// Every kind of object in the picture, once, with the best score of all
    /// the ones of that kind, best first. `rgba` is `width` x `height` pixels
    /// of 4 bytes each, with no gaps between rows. Only scores of at least
    /// `min_score` are kept.
    pub fn detect(
        &self,
        rgba: &[u8],
        width: usize,
        height: usize,
        min_score: f32,
    ) -> Result<Vec<Seen>, String> {
        if width == 0 || height == 0 || rgba.len() < width * height * 4 {
            return Err("recognition: the picture is empty or too short".into());
        }
        let input = letterbox(rgba, width, height);
        let input: Tensor = tract_ndarray::Array4::from_shape_vec((1, 3, SIZE, SIZE), input)
            .map_err(|e| format!("recognition: {e}"))?
            .into();
        let out = self
            .plan
            .run(tvec!(input.into()))
            .map_err(|e| format!("recognition: {e}"))?;
        let out = out[0]
            .to_plain_array_view::<f32>()
            .map_err(|e| format!("recognition: {e}"))?;
        let rows = anchors();
        let shape = out.shape();
        if shape.len() != 3 || shape[1] != rows || shape[2] != 5 + COCO.len() {
            return Err(format!("recognition: unexpected output {shape:?}"));
        }
        let data = out
            .as_slice()
            .ok_or("recognition: the output is not contiguous")?;
        Ok(best_per_class(data, min_score))
    }
}

/// How many boxes the model proposes: one per cell of each scale.
fn anchors() -> usize {
    STRIDES.iter().map(|s| (SIZE / s) * (SIZE / s)).sum()
}

/// The picture as the model wants it: scaled to fit in SIZE x SIZE keeping
/// its proportions, at the top left, padded with grey; as 3 planes of blue,
/// green and red (the order YOLOX was trained with), 0 to 255.
fn letterbox(rgba: &[u8], width: usize, height: usize) -> Vec<f32> {
    let r = (SIZE as f32 / width as f32).min(SIZE as f32 / height as f32);
    let nw = ((width as f32 * r) as usize).clamp(1, SIZE);
    let nh = ((height as f32 * r) as usize).clamp(1, SIZE);
    let plane = SIZE * SIZE;
    let mut out = vec![PAD; 3 * plane];
    // bilinear, sampling at the centres of the pixels
    let (sx, sy) = (width as f32 / nw as f32, height as f32 / nh as f32);
    for y in 0..nh {
        let fy = ((y as f32 + 0.5) * sy - 0.5).clamp(0.0, (height - 1) as f32);
        let (y0, wy) = (fy as usize, fy.fract());
        let y1 = (y0 + 1).min(height - 1);
        for x in 0..nw {
            let fx = ((x as f32 + 0.5) * sx - 0.5).clamp(0.0, (width - 1) as f32);
            let (x0, wx) = (fx as usize, fx.fract());
            let x1 = (x0 + 1).min(width - 1);
            let px = |xx: usize, yy: usize, c: usize| rgba[(yy * width + xx) * 4 + c] as f32;
            for (plane_i, c) in [2usize, 1, 0].into_iter().enumerate() {
                let top = px(x0, y0, c) * (1.0 - wx) + px(x1, y0, c) * wx;
                let bottom = px(x0, y1, c) * (1.0 - wx) + px(x1, y1, c) * wx;
                out[plane_i * plane + y * SIZE + x] = top * (1.0 - wy) + bottom * wy;
            }
        }
    }
    out
}

/// From the rows of the model's output (4 box values, how likely there is an
/// object, then how likely it is of each class, all but the box already
/// between 0 and 1), the best score of each class, if at least `min_score`.
/// The score of a box for a class is the two likelihoods multiplied, as in
/// YOLOX. Only the best score per class is wanted, so the boxes need no
/// decoding, nor overlapping ones merging.
fn best_per_class(data: &[f32], min_score: f32) -> Vec<Seen> {
    let width = 5 + COCO.len();
    let mut best = [0f32; COCO.len()];
    for row in data.chunks_exact(width) {
        let obj = row[4];
        if obj < min_score {
            continue;
        }
        for (b, &c) in best.iter_mut().zip(&row[5..]) {
            *b = b.max(obj * c);
        }
    }
    let mut seen: Vec<Seen> = best
        .iter()
        .zip(COCO)
        .filter(|(s, _)| **s >= min_score)
        .map(|(&score, label)| Seen { label, score })
        .collect();
    sort(&mut seen);
    seen
}

fn sort(seen: &mut [Seen]) {
    seen.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.label.cmp(b.label)));
}

/// What several pictures (of one alarm) have in them together: each kind of
/// object once, with its best score in any of them, best first.
pub fn combine(pictures: &[Vec<Seen>]) -> Vec<Seen> {
    let mut all: Vec<Seen> = Vec::new();
    for s in pictures.iter().flatten() {
        match all.iter_mut().find(|a| a.label == s.label) {
            Some(a) => a.score = a.score.max(s.score),
            None => all.push(s.clone()),
        }
    }
    sort(&mut all);
    all
}

/// What a message says when no object is recognised.
pub const NOTHING_SEEN: &str = "holy spirit🕊️";

/// For a message: "person 87%, dog 64%", or [`NOTHING_SEEN`].
pub fn describe(seen: &[Seen]) -> String {
    if seen.is_empty() {
        return NOTHING_SEEN.into();
    }
    seen.iter()
        .map(|s| format!("{} {:.0}%", s.label, s.score * 100.0))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Downloads the model to `path` from `url` unless it is already there.
/// The file must have the SHA-256 `sha256`, or it is not kept. It is written
/// under another name and then renamed, so a download cut short never looks
/// like the model.
pub fn fetch(path: impl AsRef<Path>, url: &str, sha256: &str) -> Result<(), String> {
    let path = path.as_ref();
    if path.exists() {
        return Ok(());
    }
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(120))
        .build();
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("recognition: download failed: {e}"))?;
    let mut data = Vec::new();
    resp.into_reader()
        .take(64 << 20)
        .read_to_end(&mut data)
        .map_err(|e| format!("recognition: download failed: {e}"))?;
    let got = hex(&Sha256::digest(&data));
    if !got.eq_ignore_ascii_case(sha256) {
        return Err(format!(
            "recognition: the downloaded model has SHA-256 {got}, not {sha256}"
        ));
    }
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir).map_err(|e| format!("recognition: {}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension("download");
    fs::write(&tmp, &data)
        .and_then(|_| fs::rename(&tmp, path))
        .map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("recognition: {}: {e}", path.display())
        })
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(obj: f32, class: usize, p: f32) -> Vec<f32> {
        let mut r = vec![0.0; 5 + COCO.len()];
        r[4] = obj;
        r[5 + class] = p;
        r
    }

    #[test]
    fn the_model_proposes_3549_boxes() {
        assert_eq!(anchors(), 52 * 52 + 26 * 26 + 13 * 13);
    }

    #[test]
    fn each_class_once_with_its_best_score() {
        let data = [
            row(0.9, 0, 0.9),  // person 0.81
            row(0.95, 0, 0.6), // person 0.57
            row(0.8, 16, 0.8), // dog 0.64
            row(0.9, 2, 0.4),  // car 0.36: too low
            row(0.3, 7, 1.0),  // truck 0.3: too low
        ]
        .concat();
        let seen = best_per_class(&data, 0.5);
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[0].label, "person");
        assert!((seen[0].score - 0.81).abs() < 1e-6);
        assert_eq!(seen[1].label, "dog");
        assert!((seen[1].score - 0.64).abs() < 1e-6);
    }

    #[test]
    fn combining_keeps_the_best_score_of_each_class() {
        let s = |label, score| Seen { label, score };
        let all = combine(&[
            vec![s("person", 0.6)],
            vec![s("dog", 0.7), s("person", 0.9)],
            vec![],
        ]);
        assert_eq!(all, vec![s("person", 0.9), s("dog", 0.7)]);
        assert_eq!(describe(&all), "person 90%, dog 70%");
        assert_eq!(describe(&[]), NOTHING_SEEN);
    }

    #[test]
    fn the_picture_is_scaled_into_the_top_left_and_padded() {
        // 832 x 416 of pure red: scaled to 416 x 208
        let red = [255u8, 0, 0, 255].repeat(832 * 416);
        let input = letterbox(&red, 832, 416);
        let plane = SIZE * SIZE;
        let (b, g, r) = (
            &input[..plane],
            &input[plane..2 * plane],
            &input[2 * plane..],
        );
        assert_eq!((b[0], g[0], r[0]), (0.0, 0.0, 255.0));
        let last = 207 * SIZE + 415;
        assert_eq!((b[last], r[last]), (0.0, 255.0));
        let pad = 208 * SIZE;
        assert_eq!((b[pad], g[pad], r[pad]), (PAD, PAD, PAD));
    }

    #[test]
    fn a_wrong_download_is_not_kept() {
        let dir = std::env::temp_dir().join(format!("recognition-{}", std::process::id()));
        let path = dir.join("model.onnx");
        // nothing listens on port 9 of localhost: the download fails
        assert!(fetch(&path, "http://127.0.0.1:9/model.onnx", MODEL_SHA256).is_err());
        assert!(!path.exists());
        // a file already there is not downloaded again
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, b"x").unwrap();
        assert!(fetch(&path, "http://127.0.0.1:9/model.onnx", MODEL_SHA256).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }
}
