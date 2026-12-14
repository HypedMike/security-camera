//! Tells what set an alarm off: looks for the objects of COCO (people, cars,
//! animals...) in a few frames of the alarm's clip, with the `recognition`
//! crate.

use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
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

/// The model, once it is downloaded and loaded. It can look at several
/// frames at once; [`Recognition`] limits how many alarms do.
pub struct Recognizer {
    model: OnceLock<Model>,
}

impl Recognizer {
    /// A recognizer that gets ready in the background: it downloads the model
    /// to `path` if it is not there, then loads it. Until then, and for good
    /// if that fails, it answers with an error, and `failed` is called once
    /// with why.
    pub fn start(
        path: impl Into<PathBuf>,
        failed: impl FnOnce(String) + Send + 'static,
    ) -> Arc<Recognizer> {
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
                    let _ = ready.model.set(m);
                    println!("object recognition ready ({})", path.display());
                }
                Err(e) => {
                    eprintln!("object recognition is off: {e}");
                    failed(e);
                }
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
        model.detect(&frame.pix, frame.width, frame.height, min_score)
    }
}

/// A recognizer that looks at the clips of at most a set number of alarms at
/// a time: the model takes all of a CPU core or more, and the camera must not
/// starve. The other alarms wait for their turn.
pub struct Recognition {
    pub recognizer: Arc<dyn Recognize>,
    /// how many alarms are being looked at
    busy: Mutex<usize>,
    free: Condvar,
    max: usize,
}

impl Recognition {
    /// `max` alarms at a time, at least 1.
    pub fn new(recognizer: Arc<dyn Recognize>, max: usize) -> Recognition {
        Recognition {
            recognizer,
            busy: Mutex::new(0),
            free: Condvar::new(),
            max: max.max(1),
        }
    }

    /// What is in `frames` together (see [`recognize_all`]), once it is the
    /// turn of this alarm.
    pub fn recognize_all(&self, frames: &[RgbaImage], min_score: f32) -> Result<Vec<Seen>, String> {
        {
            let busy = lock(&self.busy);
            let mut busy = self
                .free
                .wait_while(busy, |n| *n >= self.max)
                .unwrap_or_else(|e| e.into_inner());
            *busy += 1;
        }
        // the turn is given back even if the recognizer panics
        struct Turn<'a>(&'a Recognition);
        impl Drop for Turn<'_> {
            fn drop(&mut self) {
                *lock(&self.0.busy) -= 1;
                self.0.free.notify_one();
            }
        }
        let _turn = Turn(self);
        recognize_all(&*self.recognizer, frames, min_score)
    }
}

/// How many alarms are looked at at a time: RECOGNITION_MAX_ALARMS (read with
/// `get`), 1 if it is unset or not a whole number of at least 1.
pub fn max_alarms(get: impl Fn(&str) -> String) -> usize {
    let value = get("RECOGNITION_MAX_ALARMS");
    let value = value.trim();
    if value.is_empty() {
        return 1;
    }
    match value.parse::<usize>() {
        Ok(n) if n >= 1 => n,
        _ => {
            eprintln!(
                "RECOGNITION_MAX_ALARMS {value:?} is not a whole number of at least 1, using 1"
            );
            1
        }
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

    /// Counts how many frames it looks at at once, and the most ever.
    struct Slow {
        now: Mutex<usize>,
        most: Mutex<usize>,
    }
    impl Recognize for Slow {
        fn recognize(&self, _: &RgbaImage, _: f32) -> Result<Vec<Seen>, String> {
            {
                let mut now = lock(&self.now);
                *now += 1;
                let mut most = lock(&self.most);
                *most = (*most).max(*now);
            }
            thread::sleep(std::time::Duration::from_millis(30));
            *lock(&self.now) -= 1;
            Ok(vec![])
        }
    }

    fn most_at_once(max: usize, alarms: usize) -> usize {
        let slow = Arc::new(Slow {
            now: Mutex::new(0),
            most: Mutex::new(0),
        });
        let r = Arc::new(Recognition::new(slow.clone(), max));
        let threads: Vec<_> = (0..alarms)
            .map(|_| {
                let r = r.clone();
                thread::spawn(move || r.recognize_all(&[img(1)], 0.5).unwrap())
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        *lock(&slow.most)
    }

    #[test]
    fn at_most_the_set_number_of_alarms_is_looked_at_at_a_time() {
        assert_eq!(most_at_once(1, 4), 1);
        assert_eq!(most_at_once(0, 3), 1, "0 counts as 1");
        let two = most_at_once(2, 6);
        assert!((1..=2).contains(&two), "{two}");
    }

    #[test]
    fn the_number_of_alarms_is_read_from_the_environment() {
        let get = |v: &'static str| move |_: &str| v.to_owned();
        assert_eq!(max_alarms(get("")), 1);
        assert_eq!(max_alarms(get(" 3 ")), 3);
        assert_eq!(max_alarms(get("0")), 1);
        assert_eq!(max_alarms(get("-2")), 1);
        assert_eq!(max_alarms(get("two")), 1);
    }

    #[test]
    fn without_the_model_it_answers_an_error() {
        let r = Recognizer {
            model: OnceLock::new(),
        };
        assert!(r.recognize(&img(4), 0.5).is_err());
    }
}
