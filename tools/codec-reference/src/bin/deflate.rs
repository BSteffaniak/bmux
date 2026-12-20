//! Deflate fixtures: streams from flate2 (miniz_oxide), and what flate2 decodes from every
//! fixture stream and from deterministic corruptions of them.
//!
//! `deflate fixtures DIR` writes `flate2-*` streams, `expected.tsv` and `mutations.tsv`.
//! `deflate bench FILE...` times compression and decompression against switchy_deflate.

use std::io::{Read, Write};
use std::path::Path;
use std::time::Instant;

use codec_reference::{digest, mutate};
use flate2::{read, write, Compression};

const MUTATIONS: u64 = 48;

fn inputs() -> Vec<(&'static str, Vec<u8>)> {
    let mut seed = 0x1951_u32;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    let json: Vec<u8> = (0..400)
        .flat_map(|i| {
            format!(
                "{{\"row\":{i},\"cells\":[{},{},\"{}\"]}},",
                next() % 97,
                next() % 7,
                "abc".repeat((next() % 4) as usize)
            )
            .into_bytes()
        })
        .collect();
    // Filtered image rows: small signed differences and zero runs.
    let rows: Vec<u8> = (0..24_000)
        .map(|i| {
            if (i / 300) % 3 == 0 {
                0
            } else {
                (next() % 9) as u8
            }
            .wrapping_sub(4)
        })
        .collect();
    vec![("json", json), ("rows", rows)]
}

fn decode(name: &str, data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    if name.ends_with(".gz") {
        read::GzDecoder::new(data).read_to_end(&mut out)?;
    } else if name.ends_with(".deflate") {
        read::DeflateDecoder::new(data).read_to_end(&mut out)?;
    } else {
        read::ZlibDecoder::new(data).read_to_end(&mut out)?;
    }
    Ok(out)
}

fn outcome(name: &str, data: &[u8]) -> String {
    match decode(name, data) {
        Ok(out) => format!("ok\t{}\t{}", out.len(), digest(&out)),
        Err(_) => "error".to_owned(),
    }
}

fn fixtures(dir: &Path) {
    for (name, data) in inputs() {
        for level in [0, 1, 6, 9] {
            let mut zlib = write::ZlibEncoder::new(Vec::new(), Compression::new(level));
            zlib.write_all(&data).unwrap();
            std::fs::write(
                dir.join(format!("flate2-{name}-{level}.zz")),
                zlib.finish().unwrap(),
            )
            .unwrap();
        }
        let mut gzip = write::GzEncoder::new(Vec::new(), Compression::fast());
        gzip.write_all(&data).unwrap();
        std::fs::write(
            dir.join(format!("flate2-{name}.gz")),
            gzip.finish().unwrap(),
        )
        .unwrap();
    }
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| [".zz", ".gz", ".deflate"].iter().any(|e| n.ends_with(e)))
        .collect();
    names.sort();
    let mut expected = String::new();
    let mut mutations = String::new();
    for name in &names {
        let data = std::fs::read(dir.join(name)).unwrap();
        expected += &format!("{name}\t{}\n", outcome(name, &data));
        for index in 0..MUTATIONS {
            mutations += &format!(
                "{name}\t{index}\t{}\n",
                outcome(name, &mutate(&data, index))
            );
        }
    }
    std::fs::write(dir.join("expected.tsv"), expected).unwrap();
    std::fs::write(dir.join("mutations.tsv"), mutations).unwrap();
}

fn time<T>(label: &str, bytes: usize, mut f: impl FnMut() -> T) -> T {
    let mut result = f();
    let mut best = f64::MAX;
    for _ in 0..7 {
        let start = Instant::now();
        result = f();
        best = best.min(start.elapsed().as_secs_f64());
    }
    println!(
        "{label:<44} {:>9.2} ms {:>8.1} MB/s",
        best * 1e3,
        bytes as f64 / best / 1e6
    );
    result
}

fn bench(paths: &[String]) {
    for path in paths {
        let data = std::fs::read(path).unwrap();
        println!("== {path} ({} bytes)", data.len());
        for (label, level, ours) in [
            ("fast", Compression::fast(), switchy_deflate::Level::Fast),
            (
                "default",
                Compression::default(),
                switchy_deflate::Level::Balanced,
            ),
        ] {
            let theirs = time(&format!("flate2 zlib {label}"), data.len(), || {
                let mut z = write::ZlibEncoder::new(Vec::new(), level);
                z.write_all(&data).unwrap();
                z.finish().unwrap()
            });
            let mine = time(&format!("switchy_deflate zlib {ours:?}"), data.len(), || {
                switchy_deflate::compress(switchy_deflate::Format::Zlib, ours, &data)
            });
            println!(
                "  size flate2 {} bmux {} ({:+.2}%)",
                theirs.len(),
                mine.len(),
                (mine.len() as f64 / theirs.len() as f64 - 1.0) * 100.0
            );
            assert_eq!(decode("x.zz", &mine).unwrap(), data);
            time("flate2 inflate", data.len(), || {
                decode("x.zz", &theirs).unwrap()
            });
            time("switchy_deflate inflate", data.len(), || {
                switchy_deflate::decompress(switchy_deflate::Format::Zlib, &theirs, usize::MAX).unwrap()
            });
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("fixtures") => fixtures(Path::new(&args[2])),
        Some("bench") => bench(&args[2..]),
        _ => eprintln!("usage: deflate fixtures DIR | deflate bench FILE..."),
    }
}
