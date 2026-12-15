//! Prints what each file really sounds like, and what it says it is:
//! `cargo run --release -p bvault-analysis --example quality -- FILE...`. For tuning
//! the measure against real files; on Windows, give it Windows paths.

fn main() {
    for path in std::env::args().skip(1) {
        match bvault_analysis::quality_of_path(std::path::Path::new(&path)) {
            Ok(q) => println!(
                "{:?}\t{:?}\t{:?}\trate {:?}\tbits {:?}\tfake stereo {}\tclipped {}\t{path}",
                q.sounds_like,
                q.claims,
                q.cutoff_hz,
                q.real_sample_rate,
                q.real_bits,
                q.fake_stereo,
                q.clipped
            ),
            Err(e) => println!("error\t{e}\t{path}"),
        }
    }
}
