//! The bundled themes made for the gallery: whole looks, each with its own borders, in dark and
//! in light. They are bmux's own designs.

/// Name and file of each.
pub const GALLERY: &[(&str, &str)] = &[
    ("aurora", include_str!("../assets/themes/aurora.toml")),
    ("copper", include_str!("../assets/themes/copper.toml")),
    ("dune", include_str!("../assets/themes/dune.toml")),
    ("ember", include_str!("../assets/themes/ember.toml")),
    ("harbor", include_str!("../assets/themes/harbor.toml")),
    ("meadow", include_str!("../assets/themes/meadow.toml")),
    ("moss", include_str!("../assets/themes/moss.toml")),
    ("orchid", include_str!("../assets/themes/orchid.toml")),
    ("paper", include_str!("../assets/themes/paper.toml")),
    ("porcelain", include_str!("../assets/themes/porcelain.toml")),
    ("rosewater", include_str!("../assets/themes/rosewater.toml")),
    ("slate", include_str!("../assets/themes/slate.toml")),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ThemeConfig;
    use bmux_color::Rgb;

    fn color(value: Option<&String>) -> Rgb {
        Rgb::from_hex(value.expect("a complete theme")).expect("a color")
    }

    #[test]
    fn gallery_themes_are_complete_and_readable() {
        let mut light = 0;
        for (name, text) in GALLERY {
            let theme: ThemeConfig = bmux_toml::from_str(text).expect(name);
            assert_eq!(theme.name, *name);
            assert!(
                theme.description.is_some_and(|text| text.len() <= 40),
                "{name}"
            );
            let ground = color(theme.background.as_ref());
            let bar = color(theme.status.background.as_ref());
            light += usize::from(ground.relative_luminance() > 0.3);
            let text = color(theme.foreground.as_ref());
            for (what, color, under, least) in [
                ("text", text, ground, 7.0),
                (
                    "selected text",
                    text,
                    color(theme.selection_background.as_ref()),
                    4.5,
                ),
                ("cursor", color(theme.cursor.as_ref()), ground, 3.0),
                ("border", color(theme.border.active.as_ref()), ground, 3.0),
                (
                    "quiet border",
                    color(theme.border.inactive.as_ref()),
                    ground,
                    1.4,
                ),
                ("status", color(theme.status.foreground.as_ref()), bar, 4.5),
                ("tab", color(theme.status.active_window.as_ref()), bar, 4.5),
                (
                    "mode",
                    color(theme.status.mode_indicator.as_ref()),
                    bar,
                    4.5,
                ),
            ] {
                let ratio = color.contrast_ratio(under);
                assert!(ratio >= least, "{name}: {what} has only {ratio:.2}");
            }
            assert!(theme.plugins.contains_key("bmux.decoration"), "{name}");
        }
        assert!(light >= 4, "{light} light themes");
    }
}
