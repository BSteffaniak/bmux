//! Generator for the compact word lists in `src/dictionary/*.dict`.
//!
//! The sources are the ICU word break dictionaries (see `src/dictionary/README.md`). Download
//! them into a directory and run:
//!
//! ```sh
//! BMUX_TEXT_ICU_DICTS=/path/to/dir \
//!   cargo test -p bmux_text --test generate_dictionaries -- --ignored
//! ```

use std::collections::BTreeSet;
use std::path::Path;

const BLOCK: usize = 32;

fn encode(source: &str) -> Vec<u8> {
    let words: BTreeSet<Vec<char>> = source
        .lines()
        .map(|line| line.trim_start_matches('\u{FEFF}'))
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| line.split('\t').next())
        .map(str::trim)
        .filter(|word| !word.is_empty())
        .map(|word| word.chars().collect())
        .collect();
    let alphabet: Vec<char> = words
        .iter()
        .flatten()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    assert!(alphabet.len() < 255, "alphabet too large");
    let code = |c: char| u8::try_from(alphabet.binary_search(&c).unwrap() + 1).unwrap();
    let mut coded: Vec<Vec<u8>> = words
        .iter()
        .map(|w| w.iter().map(|&c| code(c)).collect::<Vec<u8>>())
        .filter(|w| w.len() < 256)
        .collect();
    coded.sort();
    coded.dedup();
    let max_len = coded.iter().map(Vec::len).max().unwrap_or(0);

    let mut data = Vec::new();
    let mut offsets = Vec::new();
    for (i, word) in coded.iter().enumerate() {
        let prefix = if i % BLOCK == 0 {
            offsets.push(u32::try_from(data.len()).unwrap());
            0
        } else {
            word.iter()
                .zip(&coded[i - 1])
                .take_while(|(a, b)| a == b)
                .count()
        };
        data.push(u8::try_from(prefix).unwrap());
        data.push(u8::try_from(word.len() - prefix).unwrap());
        data.extend_from_slice(&word[prefix..]);
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"BTD1");
    out.extend_from_slice(&u16::try_from(alphabet.len()).unwrap().to_le_bytes());
    for c in &alphabet {
        out.extend_from_slice(&u32::from(*c).to_le_bytes());
    }
    out.extend_from_slice(&u32::try_from(coded.len()).unwrap().to_le_bytes());
    out.extend_from_slice(&u16::try_from(BLOCK).unwrap().to_le_bytes());
    out.extend_from_slice(&u16::try_from(max_len).unwrap().to_le_bytes());
    out.extend_from_slice(&u32::try_from(offsets.len()).unwrap().to_le_bytes());
    for offset in offsets {
        out.extend_from_slice(&offset.to_le_bytes());
    }
    out.extend_from_slice(&data);
    out
}

#[test]
#[ignore = "needs the ICU dictionary sources in BMUX_TEXT_ICU_DICTS"]
fn regenerate_dictionaries() {
    let dir = std::env::var("BMUX_TEXT_ICU_DICTS").expect("set BMUX_TEXT_ICU_DICTS");
    let out_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dictionary");
    for (source, target) in [
        ("thaidict.txt", "thai.dict"),
        ("laodict.txt", "lao.dict"),
        ("khmerdict.txt", "khmer.dict"),
        ("burmesedict.txt", "myanmar.dict"),
    ] {
        let text = std::fs::read_to_string(Path::new(&dir).join(source)).unwrap();
        std::fs::write(out_dir.join(target), encode(&text)).unwrap();
    }
}
