//! Samples to the speakers.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, OutputCallbackInfo, SampleFormat, SizedSample, StreamConfig};

use crate::Pcm;

/// How long the sound card may take to play what it was given last, after
/// the length of the sound.
const TAIL: Duration = Duration::from_millis(300);

/// An audio output of the machine: a sound card, HDMI, a USB speaker...
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    /// What [`play_on`] takes, e.g. "alsa:front:CARD=PCH,DEV=0". It stays the
    /// same across restarts, as long as the device is there.
    pub id: String,
    /// What the system calls it. Two outputs can have the same name.
    pub name: String,
    /// Whether it is the one the system plays on by default.
    pub default: bool,
}

/// The audio outputs of the machine, in the order the system gives them.
pub fn outputs() -> Result<Vec<Output>, String> {
    let host = cpal::default_host();
    let default = host
        .default_output_device()
        .and_then(|d| d.id().ok())
        .map(|id| id.to_string());
    let devices = host
        .output_devices()
        .map_err(|e| format!("voice: audio outputs: {e}"))?;
    let mut out: Vec<Output> = Vec::new();
    for d in devices {
        let Ok(id) = d.id() else { continue };
        let id = id.to_string();
        if out.iter().any(|o| o.id == id) {
            continue;
        }
        let name = d
            .description()
            .map(|desc| desc.name().to_owned())
            .unwrap_or_else(|_| id.clone());
        out.push(Output {
            default: default.as_deref() == Some(id.as_str()),
            id,
            name,
        });
    }
    Ok(out)
}

/// Where a sound was played.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Played {
    /// On the output asked for (the default one if none was).
    AsAsked,
    /// The output asked for is not there: on the default one instead.
    OnDefaultInstead,
}

/// Plays `pcm` on the default output device and returns when it is over.
pub fn play(pcm: &Pcm) -> Result<(), String> {
    play_on(pcm, "").map(|_| ())
}

/// Plays `pcm` on the output with the id `output` (see [`outputs`]), or on
/// the default one if `output` is "" or not there, and returns when it is
/// over.
pub fn play_on(pcm: &Pcm, output: &str) -> Result<Played, String> {
    let host = cpal::default_host();
    let chosen = if output.is_empty() {
        None
    } else {
        output
            .parse::<cpal::DeviceId>()
            .ok()
            .and_then(|id| host.device_by_id(&id))
    };
    let played = if output.is_empty() || chosen.is_some() {
        Played::AsAsked
    } else {
        Played::OnDefaultInstead
    };
    let device = match chosen {
        Some(d) => d,
        None => host
            .default_output_device()
            .ok_or("voice: no audio output device")?,
    };
    play_device(pcm, &device).map(|()| played)
}

fn play_device(pcm: &Pcm, device: &cpal::Device) -> Result<(), String> {
    let supported = device
        .default_output_config()
        .map_err(|e| format!("voice: audio output: {e}"))?;
    let format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let frames = Arc::new(fit(pcm, config.sample_rate, config.channels as usize));

    match format {
        SampleFormat::F32 => run::<f32>(device, config, frames),
        SampleFormat::F64 => run::<f64>(device, config, frames),
        SampleFormat::I16 => run::<i16>(device, config, frames),
        SampleFormat::I32 => run::<i32>(device, config, frames),
        SampleFormat::I8 => run::<i8>(device, config, frames),
        SampleFormat::U16 => run::<u16>(device, config, frames),
        SampleFormat::U32 => run::<u32>(device, config, frames),
        SampleFormat::U8 => run::<u8>(device, config, frames),
        other => Err(format!("voice: audio sample format {other} not supported")),
    }
}

fn run<T>(device: &cpal::Device, config: StreamConfig, samples: Arc<Vec<f32>>) -> Result<(), String>
where
    T: SizedSample + FromSample<f32>,
{
    let length = Duration::from_secs_f64(
        samples.len() as f64 / config.channels.max(1) as f64 / config.sample_rate.max(1) as f64,
    );
    let pos = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let failed = Arc::new(AtomicBool::new(false));
    let stream = {
        let (pos, done, failed) = (pos.clone(), done.clone(), failed.clone());
        device
            .build_output_stream(
                config,
                move |out: &mut [T], _: &OutputCallbackInfo| {
                    let from = pos.load(Ordering::Relaxed);
                    for (i, o) in out.iter_mut().enumerate() {
                        *o = T::from_sample(samples.get(from + i).copied().unwrap_or(0.0));
                    }
                    let to = (from + out.len()).min(samples.len());
                    pos.store(to, Ordering::Relaxed);
                    if to == samples.len() {
                        done.store(true, Ordering::SeqCst);
                    }
                },
                move |e| {
                    eprintln!("voice: audio output: {e}");
                    failed.store(true, Ordering::SeqCst);
                },
                None,
            )
            .map_err(|e| format!("voice: audio output: {e}"))?
    };
    stream
        .play()
        .map_err(|e| format!("voice: audio output: {e}"))?;
    let start = Instant::now();

    // a device that stops asking for samples must not hang the caller
    let deadline = Instant::now() + length + Duration::from_secs(5);
    while !done.load(Ordering::SeqCst) {
        if failed.load(Ordering::SeqCst) {
            return Err("voice: the audio output stopped".into());
        }
        if Instant::now() > deadline {
            return Err("voice: the audio output does not play".into());
        }
        thread::sleep(Duration::from_millis(20));
    }
    // the card takes the first samples faster than it plays them, to fill its
    // buffer: the sound is only over once it has lasted its length
    let end = start + length + TAIL;
    if let Some(left) = end.checked_duration_since(Instant::now()) {
        thread::sleep(left);
    }
    Ok(())
}

/// The samples of `pcm` at `rate` with `channels` channels: a mono voice goes
/// to every speaker, a stereo one to the first two (both mixed if there is
/// only one). The rate is changed by linear interpolation, enough for a voice.
pub(crate) fn fit(pcm: &Pcm, rate: u32, channels: usize) -> Vec<f32> {
    let src_ch = pcm.channels.max(1);
    let src_frames = pcm.frames();
    let channels = channels.max(1);
    if src_frames == 0 || rate == 0 {
        return Vec::new();
    }
    let frame = |i: usize, c: usize| pcm.samples[i * src_ch + c];
    let at = |i: usize, out_c: usize| -> f32 {
        if channels == 1 && src_ch == 2 {
            (frame(i, 0) + frame(i, 1)) / 2.0
        } else if src_ch == 1 {
            frame(i, 0)
        } else if out_c < src_ch {
            frame(i, out_c)
        } else {
            0.0
        }
    };

    let step = pcm.rate as f64 / rate as f64;
    let out_frames = (src_frames as u64 * rate as u64 / pcm.rate.max(1) as u64) as usize;
    let mut out = Vec::with_capacity(out_frames * channels);
    for k in 0..out_frames {
        let x = k as f64 * step;
        let i = x as usize;
        let t = (x - i as f64) as f32;
        let j = (i + 1).min(src_frames - 1);
        for c in 0..channels {
            out.push(at(i, c) * (1.0 - t) + at(j, c) * t);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(rate: u32, channels: usize, samples: &[f32]) -> Pcm {
        Pcm {
            rate,
            channels,
            samples: samples.to_vec(),
        }
    }

    #[test]
    fn same_rate_and_channels_is_a_copy() {
        let p = pcm(48_000, 1, &[0.1, 0.2, 0.3]);
        assert_eq!(fit(&p, 48_000, 1), [0.1, 0.2, 0.3]);
    }

    #[test]
    fn mono_goes_to_every_speaker() {
        let p = pcm(48_000, 1, &[0.5, -0.5]);
        assert_eq!(fit(&p, 48_000, 2), [0.5, 0.5, -0.5, -0.5]);
    }

    #[test]
    fn stereo_on_one_speaker_is_mixed_and_extra_speakers_are_quiet() {
        let p = pcm(48_000, 2, &[1.0, 0.0, 0.2, 0.4]);
        assert_eq!(fit(&p, 48_000, 1), [0.5, 0.3]);
        assert_eq!(fit(&p, 48_000, 3), [1.0, 0.0, 0.0, 0.2, 0.4, 0.0]);
    }

    #[test]
    fn rate_changes_keep_the_length_and_interpolate() {
        let p = pcm(48_000, 1, &[0.0, 1.0, 0.0, -1.0]);
        // 24 kHz: every other sample
        assert_eq!(fit(&p, 24_000, 1), [0.0, 0.0]);
        // 96 kHz: half way between the samples
        assert_eq!(
            fit(&p, 96_000, 1),
            [0.0, 0.5, 1.0, 0.5, 0.0, -0.5, -1.0, -1.0]
        );
        let long = pcm(48_000, 1, &vec![0.0; 48_000]);
        assert_eq!(fit(&long, 44_100, 2).len(), 44_100 * 2);
    }

    #[test]
    fn nothing_in_nothing_out() {
        assert!(fit(&pcm(48_000, 1, &[]), 48_000, 2).is_empty());
    }
}
