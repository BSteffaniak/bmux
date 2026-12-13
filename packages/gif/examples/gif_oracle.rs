//! Writes the animation encoder's oracle cases for `tests/oracle/verify.sh`:
//! for each case `NAME.gif`, `NAME.screens` (the expected screens, RGBA with
//! one-bit alpha, back to back) and `NAME.durations` (one per line).
//!
//! `cargo run -p bmux_gif --example gif_oracle -- DIR`

#[path = "../tests/oracle/cases.rs"]
mod cases;
#[path = "../tests/oracle/playback.rs"]
mod playback;

fn main() {
    let dir = std::env::args().nth(1).expect("usage: gif_oracle DIR");
    let dir = std::path::Path::new(&dir);
    std::fs::create_dir_all(dir).unwrap();
    for case in cases::cases() {
        let gif = playback::encode(&case);
        let expected = playback::expected(&case);
        assert_eq!(
            playback::decoded(&gif),
            expected,
            "{}: our decoder disagrees",
            case.name
        );
        std::fs::write(dir.join(format!("{}.gif", case.name)), &gif).unwrap();
        let screens: Vec<u8> = expected
            .iter()
            .flat_map(|(screen, _)| screen.clone())
            .collect();
        std::fs::write(dir.join(format!("{}.screens", case.name)), screens).unwrap();
        let durations: String = expected
            .iter()
            .map(|(_, duration)| format!("{duration}\n"))
            .collect();
        std::fs::write(dir.join(format!("{}.durations", case.name)), durations).unwrap();
        println!(
            "{}\t{}x{}\t{} bytes\t{}",
            case.name,
            case.width,
            case.height,
            gif.len(),
            switchy_digest::sha256_hex(&gif)
        );
    }
}
