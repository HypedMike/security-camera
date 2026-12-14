//! Runs the real model on a photo. It needs the model and a JPEG, which are
//! not in the repository, so it only runs when RECOGNITION_MODEL and
//! RECOGNITION_IMAGE give their paths, and RECOGNITION_EXPECT the label that
//! must be seen (e.g. "dog").

use std::time::Instant;

#[test]
fn the_model_sees_what_is_in_the_photo() {
    let (Ok(model), Ok(image), Ok(expect)) = (
        std::env::var("RECOGNITION_MODEL"),
        std::env::var("RECOGNITION_IMAGE"),
        std::env::var("RECOGNITION_EXPECT"),
    ) else {
        eprintln!("skipped: RECOGNITION_MODEL, RECOGNITION_IMAGE or RECOGNITION_EXPECT not set");
        return;
    };
    let t = Instant::now();
    let m = recognition::Model::load(&model).unwrap();
    eprintln!("loaded in {:?}", t.elapsed());

    let mut dec = jpeg_decoder::Decoder::new(std::fs::File::open(&image).unwrap());
    let rgb = dec.decode().unwrap();
    let info = dec.info().unwrap();
    let rgba: Vec<u8> = rgb
        .chunks_exact(3)
        .flat_map(|p| [p[0], p[1], p[2], 255])
        .collect();

    let t = Instant::now();
    let seen = m
        .detect(&rgba, info.width as usize, info.height as usize, 0.3)
        .unwrap();
    eprintln!(
        "detected in {:?}: {}",
        t.elapsed(),
        recognition::describe(&seen)
    );
    assert!(seen.iter().any(|s| s.label == expect), "{seen:?}");
}
