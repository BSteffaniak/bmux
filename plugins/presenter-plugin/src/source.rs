//! Source loading is explicit and local; remote viewers never execute deck providers.
use bmux_error::{Context, Result, ensure};
use bmux_presenter::Deck;
use std::path::Path;

const MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;

pub(crate) fn load(path: &Path) -> Result<Deck> {
    Ok(loaded(path)?.deck)
}

pub(crate) fn loaded(path: &Path) -> Result<bmux_presenter_runtime::loader::LoadedDeck> {
    let path = std::fs::canonicalize(path)?;
    let base = path.parent().context("deck requires parent directory")?;
    let loader = bmux_presenter_runtime::loader::SourceLoader {
        root: base.to_owned(),
        limits: bmux_presenter_runtime::Limits::default(),
        mermaid: Some(mermaid_font()),
    };
    ensure!(
        path.extension().is_none_or(|ext| ext != "rs"),
        "CLI .rs compilation is outside scope; linked Rust applications construct Deck and Host directly (see examples/linked_host.rs)"
    );
    if path.extension().is_some_and(|ext| ext == "json") {
        let bytes = std::fs::read(&path)?;
        ensure!(
            bytes.len() <= MAX_SOURCE_BYTES,
            "deck exceeds source budget"
        );
        let deck: Deck = serde_json::from_slice(&bytes)?;
        return loader.prepare(deck, base).map_err(bmux_error::Error::from);
    }
    let loaded = loader.load_markdown(&path)?;
    ensure!(!loaded.deck.slides.is_empty(), "deck contains no slides");
    Ok(loaded)
}

/// Diagrams are measured and painted with the bundled monospace diagram font, which the
/// rasterizer loads, so boxes fit their labels without host fonts.
pub(crate) fn mermaid_font() -> bmux_presenter_runtime::loader::DiagramFont {
    bmux_presenter_runtime::loader::DiagramFont::Monospace {
        family: bmux_fonts::DIAGRAM_FONT_FAMILY.into(),
        // JetBrains Mono, the font's base, advances 600 of 1000 units per character.
        advance_em: 0.6,
    }
}

pub(crate) fn credential(path: &Path) -> Result<String> {
    let metadata = std::fs::metadata(path).context("reading credential metadata")?;
    ensure!(
        metadata.is_file() && metadata.len() <= 4096,
        "credential must be a bounded regular file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            metadata.permissions().mode() & 0o077 == 0,
            "credential file must not be group/world accessible"
        );
    }
    let secret = std::fs::read_to_string(path).context("reading private credential file")?;
    let secret = secret.trim().to_owned();
    ensure!(
        secret.len() >= 32 && secret.len() <= 256,
        "credential must contain between 32 and 256 bytes"
    );
    Ok(secret)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_mermaid_loads_without_worker_discovery() {
        let dir = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = dir.path().join("deck.md");
        std::fs::write(
            &path,
            "# Diagram\n\n```mermaid\nflowchart LR\nA[Hello] --> B[World]\n```\n",
        )
        .unwrap();
        let loaded = loaded(&path).unwrap();
        assert_eq!(loaded.assets.len(), 1);
        assert_eq!(loaded.assets[0].media_type, "image/svg+xml");
        assert!(String::from_utf8_lossy(&loaded.assets[0].bytes).contains("Hello"));
    }

    #[test]
    fn mermaid_failures_preserve_actionable_diagnostics_and_source() {
        let dir = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = dir.path().join("deck.md");
        let source = "# Diagram\n\n```mermaid\nflowchart LR\nA -->\n```\n";
        std::fs::write(&path, source).unwrap();
        let error = match loaded(&path) {
            Ok(_) => panic!("invalid syntax must fail"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("invalid Mermaid diagram"));
        assert!(error.to_string().contains("line 2"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
    }

    #[test]
    fn mermaid_directives_render_with_the_diagram_font() {
        let dir = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = dir.path().join("deck.md");
        std::fs::write(
            &path,
            "# Diagram\n\n```mermaid\n%%{init: {'theme': 'dark'}}%%\nflowchart LR\nA --> B\n```\n",
        )
        .unwrap();
        let loaded = loaded(&path).unwrap();
        let svg = String::from_utf8_lossy(&loaded.assets[0].bytes);
        assert!(svg.contains(bmux_fonts::DIAGRAM_FONT_FAMILY));
    }

    #[test]
    fn rejects_missing_sources_without_terminal_io() {
        assert!(load(Path::new("/nonexistent/bmux-presentation-deck.md")).is_err());
    }
}
