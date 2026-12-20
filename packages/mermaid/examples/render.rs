//! Render a Mermaid file: `cargo run -p bmux_mermaid --example render -- FILE [--svg|--ascii]`.

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: render FILE [--svg|--ascii]");
        std::process::exit(2);
    };
    let mode = args.next().unwrap_or_default();
    let source = match std::fs::read_to_string(&path) {
        Ok(source) => source,
        Err(error) => {
            eprintln!("{path}: {error}");
            std::process::exit(1);
        }
    };
    let parsed = match bmux_mermaid::parse(&source) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("{path}: {error}");
            std::process::exit(1);
        }
    };
    if mode == "--svg" {
        println!("{}", parsed.to_svg(&bmux_mermaid::SvgOptions::default()));
    } else {
        let options = bmux_mermaid::CellOptions {
            ascii: mode == "--ascii",
        };
        print!("{}", parsed.to_cells(&options).to_text());
    }
}
