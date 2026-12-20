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
pub use speaker::play;

/// Decodes an Ogg Opus file and plays it to the end on the default output
/// device.
pub fn play_ogg_opus(data: &[u8]) -> Result<(), String> {
    play(&decode(data)?)
}
