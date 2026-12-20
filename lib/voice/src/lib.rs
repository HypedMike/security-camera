//! Plays Telegram voice notes on the speakers of the machine.
//!
//! A voice note is an Ogg file with one Opus stream in it ([RFC 7845]). It is
//! decoded in Rust, with no native codec library ([`decode`]), and played on
//! the default output device ([`play`]).
//!
//! [RFC 7845]: https://www.rfc-editor.org/rfc/rfc7845

mod decode;
mod speaker;

pub use decode::{Pcm, decode};
pub use speaker::{Output, Played, outputs, play, play_on};

/// Decodes an Ogg Opus file and plays it to the end on the default output
/// device.
pub fn play_ogg_opus(data: &[u8]) -> Result<(), String> {
    play(&decode(data)?)
}

/// Decodes an Ogg Opus file and plays it to the end on the output with the id
/// `output`, or on the default one if it is "" or not there (see
/// [`play_on`]).
pub fn play_ogg_opus_on(data: &[u8], output: &str) -> Result<Played, String> {
    play_on(&decode(data)?, output)
}
