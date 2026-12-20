//! Plays the voice notes sent to the chat on the speakers of the machine, one
//! at a time in the order they came, and reacts to each with 👌 once it has
//! been played. A voice note that can't be played is told in the chat.
//!
//! They are played on the audio output chosen with /speaker, or on the
//! default one of the system if none was chosen or the chosen one is not
//! there (which is told in the chat, once).

use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use voice::{Output, Played};

use crate::telegram::{Chat, Files, Voice};
use crate::util::lock;

/// The reaction to a voice note that was played. Not 👍: on an alarm that
/// asks for its GIF.
pub const PLAYED: &str = "👌";

/// The longest list of outputs sent: Telegram takes messages of at most 4096
/// characters.
const MAX_LIST: usize = 3500;

/// Plays an Ogg Opus file on the output with an id, see [`Speakers::play`].
pub type PlayOn = dyn Fn(&[u8], &str) -> Result<Played, String> + Send + Sync;

/// The speakers of the machine: [`Speakers::system`] is the real ones, the
/// tests use fakes.
pub struct Speakers {
    /// Plays the sound of an Ogg Opus file on the output with that id ("" is
    /// the default one), returning when it is over.
    pub play: Box<PlayOn>,
    /// The audio outputs there are.
    pub list: Box<dyn Fn() -> Result<Vec<Output>, String> + Send + Sync>,
}

impl Speakers {
    pub fn system() -> Speakers {
        Speakers {
            play: Box::new(voice::play_ogg_opus_on),
            list: Box::new(voice::outputs),
        }
    }
}

/// The queue of voice notes waiting to be played, and the output they are
/// played on.
pub struct VoiceNotes {
    queue: Mutex<Sender<Voice>>,
    speakers: Arc<Speakers>,
    /// The id of the chosen output, "" for the default one.
    output: Arc<Mutex<String>>,
}

impl VoiceNotes {
    /// Starts the thread that plays the voice notes given to [`queue`] on
    /// the output with the id `output` ("" for the default one).
    ///
    /// [`queue`]: VoiceNotes::queue
    pub fn start(
        files: Arc<dyn Files>,
        chat: Arc<dyn Chat>,
        speakers: Speakers,
        output: &str,
    ) -> VoiceNotes {
        let speakers = Arc::new(speakers);
        let output = Arc::new(Mutex::new(output.to_owned()));
        let (tx, rx) = mpsc::channel::<Voice>();
        {
            let (speakers, output) = (speakers.clone(), output.clone());
            thread::spawn(move || {
                // the missing output the chat was last told about
                let mut told_missing = String::new();
                for v in rx {
                    let out = lock(&output).clone();
                    handle(&*files, &*chat, &speakers, &out, &mut told_missing, &v);
                }
            });
        }
        VoiceNotes {
            queue: Mutex::new(tx),
            speakers,
            output,
        }
    }

    /// Adds a voice note to the queue. It returns at once.
    pub fn queue(&self, v: &Voice) {
        // the thread only ends with the program
        let _ = lock(&self.queue).send(v.clone());
    }

    /// The audio outputs of the machine.
    pub fn outputs(&self) -> Result<Vec<Output>, String> {
        (self.speakers.list)()
    }

    /// The id of the chosen output, "" for the default one.
    pub fn output(&self) -> String {
        lock(&self.output).clone()
    }

    /// Chooses the output of the next voice notes by its id, "" for the
    /// default one.
    pub fn set_output(&self, id: &str) {
        *lock(&self.output) = id.to_owned();
    }
}

fn handle(
    files: &dyn Files,
    chat: &dyn Chat,
    speakers: &Speakers,
    output: &str,
    told_missing: &mut String,
    v: &Voice,
) {
    println!("Playing the voice note from {} ({} s)", v.from, v.duration);
    let played = files
        .download(&v.file_id)
        .and_then(|ogg| (speakers.play)(&ogg, output));
    let tell = |text: &str| {
        if let Err(e) = chat.send_message(text) {
            eprintln!("voice note: {e}");
        }
    };
    match played {
        Ok(played) => {
            if played == Played::OnDefaultInstead && told_missing != output {
                *told_missing = output.to_owned();
                tell(&format!(
                    "The speaker {output} is not there: the voice notes are played on the \
                     default one until it is back. Send /speaker to choose another."
                ));
            }
            if played == Played::AsAsked {
                told_missing.clear();
            }
            if let Err(e) = files.react(v.id, PLAYED) {
                eprintln!("voice note: reaction: {e}");
            }
        }
        Err(e) => {
            eprintln!("voice note from {}: {e}", v.from);
            tell(&failed_message(&v.from, &e));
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

/// The answer to /speaker: the outputs, numbered from 1, with the chosen one
/// and the default one marked.
pub fn outputs_text(outputs: &[Output], chosen: &str) -> String {
    let mut text = String::from(
        "Speakers for the voice notes. Send /speaker <number> to choose one, \
         /speaker default for the one of the system.\n",
    );
    for (i, o) in outputs.iter().enumerate() {
        let mut line = format!("\n{}. {} ({})", i + 1, o.name, o.id);
        if o.default {
            line.push_str(" [system default]");
        }
        if o.id == chosen || (chosen.is_empty() && o.default) {
            line.push_str(" ← playing here");
        }
        if text.len() + line.len() > MAX_LIST {
            text.push_str(&format!("\n… and {} more", outputs.len() - i));
            break;
        }
        text.push_str(&line);
    }
    if outputs.is_empty() {
        text.push_str("\nNone: this machine has no audio output.");
    }
    if !chosen.is_empty() && !outputs.iter().any(|o| o.id == chosen) {
        text.push_str(&format!(
            "\n\nThe chosen speaker {chosen} is not there: the voice notes are played on the \
             default one until it is back."
        ));
    }
    text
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
            Speakers {
                play: Box::new(move |ogg, output| {
                    let name = String::from_utf8_lossy(ogg).into_owned();
                    if name == "broken" {
                        return Err("voice: bad Opus packet".into());
                    }
                    // a voice note takes a while: the next one must wait for it
                    thread::sleep(Duration::from_millis(30));
                    if output == "alsa:gone" {
                        log.push(format!("played {name} on the default"));
                        return Ok(Played::OnDefaultInstead);
                    }
                    log.push(format!("played {name} on {output:?}"));
                    Ok(Played::AsAsked)
                }),
                list: Box::new(|| Ok(outputs())),
            },
            "",
        )
    }

    fn outputs() -> Vec<Output> {
        vec![
            Output {
                id: "alsa:default".into(),
                name: "default".into(),
                default: true,
            },
            Output {
                id: "alsa:hdmi".into(),
                name: "HDMI".into(),
                default: false,
            },
        ]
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
                "played first on \"\"",
                "react 1 👌",
                "download second",
                "played second on \"\"",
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
                "played fine on \"\"",
                "react 3 👌",
            ]
        );
    }

    #[test]
    fn the_chosen_output_is_used_and_a_missing_one_told_once() {
        let fake = Arc::new(Fake::default());
        let notes = notes(&fake);
        notes.set_output("alsa:hdmi");
        assert_eq!(notes.output(), "alsa:hdmi");
        notes.queue(&voice(1, "a"));
        fake.wait_for(3);
        notes.set_output("alsa:gone");
        notes.queue(&voice(2, "b"));
        notes.queue(&voice(3, "c"));
        let log = fake.wait_for(10);
        assert_eq!(
            log,
            [
                "download a",
                "played a on \"alsa:hdmi\"",
                "react 1 👌",
                "download b",
                "played b on the default",
                "send The speaker alsa:gone is not there: the voice notes are played on the \
                 default one until it is back. Send /speaker to choose another.",
                "react 2 👌",
                "download c",
                "played c on the default",
                "react 3 👌",
            ]
        );
        assert_eq!(notes.outputs().unwrap(), outputs());
    }

    #[test]
    fn outputs_are_numbered_with_the_chosen_one_marked() {
        let text = outputs_text(&outputs(), "");
        assert!(
            text.contains(
                "\n1. default (alsa:default) [system default] ← playing here\n2. HDMI (alsa:hdmi)"
            ),
            "{text}"
        );
        let text = outputs_text(&outputs(), "alsa:hdmi");
        assert!(
            text.contains("1. default (alsa:default) [system default]\n"),
            "{text}"
        );
        assert!(
            text.contains("2. HDMI (alsa:hdmi) ← playing here"),
            "{text}"
        );
        assert!(!text.contains("not there"), "{text}");
        let text = outputs_text(&outputs(), "alsa:usb");
        assert!(
            text.contains("The chosen speaker alsa:usb is not there"),
            "{text}"
        );
        assert!(!text.contains("playing here"), "{text}");
        assert!(outputs_text(&[], "").contains("no audio output"));
    }

    #[test]
    fn a_long_list_is_cut_for_telegram() {
        let many: Vec<Output> = (0..200)
            .map(|i| Output {
                id: format!("alsa:surround71:CARD=PCH,DEV={i}"),
                name: "HDA Intel PCH, ALC892 Analog, 7.1 Surround output to Front, Center, Rear and Side speakers".into(),
                default: false,
            })
            .collect();
        let text = outputs_text(&many, "");
        assert!(text.chars().count() < 4096, "{}", text.len());
        assert!(text.contains("more"), "{text}");
    }
}
