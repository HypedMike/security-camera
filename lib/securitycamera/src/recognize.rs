//! Tells what set an alarm off: looks for the objects of COCO (people, cars,
//! animals...) in a few frames of the alarm's clip, with the `recognition`
//! crate.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use gif::RgbaImage;
use recognition::{Model, Seen};

use crate::util::lock;

/// Finds the objects in a frame. [`Recognizer`] is the real one; the tests
/// use a fake.
pub trait Recognize: Send + Sync {
    /// The kinds of object in the frame with at least `min_score` of
    /// certainty, best first.
    fn recognize(&self, frame: &RgbaImage, min_score: f32) -> Result<Vec<Seen>, String>;
}

/// The model, once it is downloaded and loaded.
pub struct Recognizer {
    /// One frame at a time: the model takes all of a CPU core or more, and
    /// the camera must not starve.
    model: OnceLock<Mutex<Model>>,
}

impl Recognizer {
    /// A recognizer that gets ready in the background: it downloads the model
    /// to `path` if it is not there, then loads it. Until then, and for good
    /// if that fails, it answers with an error.
    pub fn start(path: impl Into<PathBuf>) -> Arc<Recognizer> {
        let r = Arc::new(Recognizer {
            model: OnceLock::new(),
        });
        let (path, ready) = (path.into(), r.clone());
        thread::spawn(move || {
            let loaded =
                recognition::fetch(&path, recognition::MODEL_URL, recognition::MODEL_SHA256)
                    .and_then(|()| Model::load(&path));
            match loaded {
                Ok(m) => {
                    let _ = ready.model.set(Mutex::new(m));
                    println!("object recognition ready ({})", path.display());
                }
                Err(e) => eprintln!("object recognition is off: {e}"),
            }
        });
        r
    }
}

impl Recognize for Recognizer {
    fn recognize(&self, frame: &RgbaImage, min_score: f32) -> Result<Vec<Seen>, String> {
        let model = self
            .model
            .get()
            .ok_or("recognition: the model is not loaded")?;
        lock(model).detect(&frame.pix, frame.width, frame.height, min_score)
    }
}

/// Up to `n` of `frames`, spread evenly from the first to the last.
pub fn pick<T: Clone>(frames: &[T], n: usize) -> Vec<T> {
    let len = frames.len();
    if n == 0 || len == 0 {
        return Vec::new();
    }
    if len <= n {
        return frames.to_vec();
    }
    if n == 1 {
        return vec![frames[len / 2].clone()];
    }
    (0..n)
        .map(|i| frames[i * (len - 1) / (n - 1)].clone())
        .collect()
}

/// What is in `frames` together, each kind of object once with its best
/// score. `Err` only if no frame could be looked at.
pub fn recognize_all(
    r: &dyn Recognize,
    frames: &[RgbaImage],
    min_score: f32,
) -> Result<Vec<Seen>, String> {
    let mut found = Vec::new();
    let mut last_err = None;
    for f in frames {
        match r.recognize(f, min_score) {
            Ok(s) => found.push(s),
            Err(e) => last_err = Some(e),
        }
    }
    match (found.is_empty(), last_err) {
        (true, Some(e)) => Err(e),
        _ => Ok(recognition::combine(&found)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_picked_from_the_whole_clip() {
        let f: Vec<u32> = (0..13).collect();
        assert_eq!(pick(&f, 5), vec![0, 3, 6, 9, 12]);
        assert_eq!(pick(&f, 1), vec![6]);
        assert_eq!(pick(&f[..3], 5), vec![0, 1, 2]);
        assert!(pick(&f, 0).is_empty());
        assert!(pick::<u32>(&[], 5).is_empty());
    }

    struct Fake;
    impl Recognize for Fake {
        fn recognize(&self, f: &RgbaImage, _: f32) -> Result<Vec<Seen>, String> {
            match f.width {
                0 => Err("broken".into()),
                w => Ok(vec![Seen {
                    label: "person",
                    score: w as f32 / 100.0,
                }]),
            }
        }
    }

    fn img(width: usize) -> RgbaImage {
        RgbaImage {
            width,
            height: 1,
            pix: vec![0; width * 4],
        }
    }

    #[test]
    fn the_best_score_of_all_frames_counts_and_failures_are_skipped() {
        let seen = recognize_all(&Fake, &[img(40), img(0), img(80)], 0.5).unwrap();
        assert_eq!(seen.len(), 1);
        assert!((seen[0].score - 0.8).abs() < 1e-6);
        assert_eq!(recognize_all(&Fake, &[img(0)], 0.5).unwrap_err(), "broken");
        assert!(recognize_all(&Fake, &[], 0.5).unwrap().is_empty());
    }

    #[test]
    fn without_the_model_it_answers_an_error() {
        let r = Recognizer {
            model: OnceLock::new(),
        };
        assert!(r.recognize(&img(4), 0.5).is_err());
    }
}
