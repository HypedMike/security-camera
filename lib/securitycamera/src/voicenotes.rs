//! Plays the voice notes sent to the chat on the speakers of the machine, one
//! at a time in the order they came, and reacts to each with 👌 once it has
//! been played. A voice note that can't be played is told in the chat.

use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::telegram::{Chat, Files, Voice};

/// The reaction to a voice note that was played. Not 👍: on an alarm that
/// asks for its GIF.
pub const PLAYED: &str = "👌";

/// Plays the sound of an Ogg Opus file, returning when it is over.
pub type Play = Box<dyn Fn(&[u8]) -> Result<(), String> + Send>;

/// The queue of voice notes waiting to be played.
pub struct VoiceNotes {
    queue: Mutex<Sender<Voice>>,
}

impl VoiceNotes {
    /// Starts the thread that plays the voice notes given to [`queue`].
    ///
    /// [`queue`]: VoiceNotes::queue
    pub fn start(files: Arc<dyn Files>, chat: Arc<dyn Chat>, play: Play) -> VoiceNotes {
        let (tx, rx) = mpsc::channel::<Voice>();
        thread::spawn(move || {
            for v in rx {
                handle(&*files, &*chat, &play, &v);
            }
        });
        VoiceNotes {
            queue: Mutex::new(tx),
        }
    }

    /// Adds a voice note to the queue. It returns at once.
    pub fn queue(&self, v: &Voice) {
        // the thread only ends with the program
        let _ = self
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(v.clone());
    }
}

fn handle(files: &dyn Files, chat: &dyn Chat, play: &Play, v: &Voice) {
    println!("Playing the voice note from {} ({} s)", v.from, v.duration);
    let played = files.download(&v.file_id).and_then(|ogg| play(&ogg));
    match played {
        Ok(()) => {
            if let Err(e) = files.react(v.id, PLAYED) {
                eprintln!("voice note: reaction: {e}");
            }
        }
        Err(e) => {
            eprintln!("voice note from {}: {e}", v.from);
            if let Err(e) = chat.send_message(&failed_message(&v.from, &e)) {
                eprintln!("voice note: {e}");
            }
        }
    }
}

fn failed_message(from: &str, e: &str) -> String {
    let e = e
        .strip_prefix("voice: ")
        .or_else(|| e.strip_prefix("telegram: "))
        .unwrap_or(e);
    format!("Could not play the voice note from {from}: {e}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct Fake {
        log: Mutex<Vec<String>>,
    }

    impl Fake {
        fn push(&self, s: String) {
            self.log.lock().unwrap().push(s);
        }
        fn wait_for(&self, n: usize) -> Vec<String> {
            let until = Instant::now() + Duration::from_secs(5);
            loop {
                let log = self.log.lock().unwrap().clone();
                if log.len() >= n || Instant::now() > until {
                    return log;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Files for Fake {
        fn download(&self, file_id: &str) -> Result<Vec<u8>, String> {
            self.push(format!("download {file_id}"));
            if file_id == "gone" {
                return Err("telegram: download: status 404".into());
            }
            Ok(file_id.as_bytes().to_vec())
        }
        fn react(&self, message_id: i64, emoji: &str) -> Result<(), String> {
            self.push(format!("react {message_id} {emoji}"));
            Ok(())
        }
    }

    impl Chat for Fake {
        fn send(&self, text: &str) -> Result<i64, String> {
            self.push(format!("send {text}"));
            Ok(1)
        }
        fn send_photo(&self, _: &[u8], _: &str) -> Result<(), String> {
            unreachable!()
        }
        fn send_animation(&self, _: &[u8], _: &str) -> Result<(), String> {
            unreachable!()
        }
        fn send_animation_reply(&self, _: &[u8], _: &str, _: i64) -> Result<(), String> {
            unreachable!()
        }
        fn send_web_app_button(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            unreachable!()
        }
        fn edit(&self, _: i64, _: &str) -> Result<(), String> {
            unreachable!()
        }
    }

    fn voice(id: i64, file_id: &str) -> Voice {
        Voice {
            id,
            file_id: file_id.into(),
            duration: 2,
            from: "bob".into(),
        }
    }

    fn notes(fake: &Arc<Fake>) -> VoiceNotes {
        let log = fake.clone();
        VoiceNotes::start(
            fake.clone(),
            fake.clone(),
            Box::new(move |ogg| {
                let name = String::from_utf8_lossy(ogg).into_owned();
                if name == "broken" {
                    return Err("voice: bad Opus packet".into());
                }
                // a voice note takes a while: the next one must wait for it
                thread::sleep(Duration::from_millis(30));
                log.push(format!("played {name}"));
                Ok(())
            }),
        )
    }

    #[test]
    fn voice_notes_are_played_in_order_and_reacted_to() {
        let fake = Arc::new(Fake::default());
        let notes = notes(&fake);
        notes.queue(&voice(1, "first"));
        notes.queue(&voice(2, "second"));
        assert_eq!(
            fake.wait_for(6),
            [
                "download first",
                "played first",
                "react 1 👌",
                "download second",
                "played second",
                "react 2 👌",
            ]
        );
    }

    #[test]
    fn failures_are_told_and_the_queue_goes_on() {
        let fake = Arc::new(Fake::default());
        let notes = notes(&fake);
        notes.queue(&voice(1, "gone"));
        notes.queue(&voice(2, "broken"));
        notes.queue(&voice(3, "fine"));
        assert_eq!(
            fake.wait_for(7),
            [
                "download gone",
                "send Could not play the voice note from bob: download: status 404",
                "download broken",
                "send Could not play the voice note from bob: bad Opus packet",
                "download fine",
                "played fine",
                "react 3 👌",
            ]
        );
    }
}
