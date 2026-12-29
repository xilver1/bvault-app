//! How long each part of the analysis takes on the files given:
//! `cargo run --release -p bvault-analysis --example timing -- FILE...`.
use std::time::Instant;

fn main() {
    for path in std::env::args().skip(1) {
        let path = std::path::Path::new(&path);
        let ext = path.extension().and_then(|e| e.to_str());
        let t = Instant::now();
        let audio =
            bvault_analysis::decode(Box::new(std::fs::File::open(path).unwrap()), ext, |_, _| {})
                .unwrap();
        let decode = t.elapsed().as_secs_f64();
        let t = Instant::now();
        bvault_analysis::quality_of_path(path).unwrap();
        let quality = t.elapsed().as_secs_f64();
        let t = Instant::now();
        let opts = bvault_analysis::AnalyzeOptions {
            bpm_range: Default::default(),
        };
        bvault_analysis::analyze_path(path, &opts).unwrap();
        let full = t.elapsed().as_secs_f64();
        println!(
            "{:.0} s of audio\tdecode {decode:.2} s\tdecode+quality {quality:.2} s\tfull analysis {full:.2} s\tquality alone ~{:.2} s",
            audio.duration_secs,
            quality - decode
        );
    }
}
