//! How much music and speech each 16 kHz mono WAV holds, and whether it counts as music:
//! `cargo run --release -p phototag-server --example music -- a.wav b.wav`
fn main() -> anyhow::Result<()> {
    for path in std::env::args().skip(1) {
        let h = phototag_server::music::listen(&std::fs::read(&path)?)?;
        println!("{:.3} {:.3} {} {path}", h.music, h.speech, h.is_music());
    }
    Ok(())
}
