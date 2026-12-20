//! Decodes a real voice note: 1.5 s of a 440 Hz tone, encoded by libopus in
//! VOIP mode at 16 kb/s like the Telegram app does (tests/voice.ogg).

const VOICE: &[u8] = include_bytes!("voice.ogg");

#[test]
fn decodes_the_voice_note() {
    let pcm = voice::decode(VOICE).unwrap();
    assert_eq!((pcm.rate, pcm.channels), (48_000, 1));
    // the end granule says 72000 samples once pre-skip is taken out
    assert_eq!(pcm.frames(), 72_000);
    // a 440 Hz tone: 880 zero crossings a second, in the middle of the clip
    let mid = &pcm.samples[12_000..60_000];
    let crossings = mid
        .windows(2)
        .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
        .count();
    assert!(
        (860..=900).contains(&crossings),
        "{crossings} crossings in 1 s"
    );
    // the tone was at 12000/32768 of full scale
    let rms = (mid.iter().map(|s| s * s).sum::<f32>() / mid.len() as f32).sqrt();
    assert!((0.2..0.32).contains(&rms), "rms {rms}");
}

#[test]
fn a_cut_file_is_an_error_not_a_panic() {
    for len in [10, 100, VOICE.len() / 2] {
        let _ = voice::decode(&VOICE[..len]);
    }
    assert!(voice::decode(&VOICE[..100]).is_err());
}
