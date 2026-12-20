//! Themes: colours for every [`Role`], derived from Mermaid's built-in theme palettes and
//! `themeVariables` overrides.

use crate::config::{Config, ThemeName};
use crate::scene::{Role, TaskState};
use crate::style::{Rgb, hsl};

/// Resolved colours for one role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoleColors {
    /// Fill.
    pub fill: Option<Rgb>,
    /// Stroke / line.
    pub stroke: Rgb,
    /// Text.
    pub text: Rgb,
}

/// A resolved theme.
#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    /// Theme name.
    pub name: ThemeName,
    /// Canvas background.
    pub background: Rgb,
    /// Node fill.
    pub primary: Rgb,
    /// Node border.
    pub primary_border: Rgb,
    /// Node text.
    pub primary_text: Rgb,
    /// Secondary fill (alternate nodes, sections).
    pub secondary: Rgb,
    /// Tertiary fill.
    pub tertiary: Rgb,
    /// Edges.
    pub line: Rgb,
    /// General text.
    pub text: Rgb,
    /// Cluster fill.
    pub cluster_fill: Rgb,
    /// Cluster border.
    pub cluster_border: Rgb,
    /// Note fill.
    pub note_fill: Rgb,
    /// Note border.
    pub note_border: Rgb,
    /// Note text.
    pub note_text: Rgb,
    /// Edge label background.
    pub edge_label_background: Rgb,
    /// Sequence activation fill.
    pub activation: Rgb,
    /// Grid lines.
    pub grid: Rgb,
    /// Done / critical task colours.
    pub done: Rgb,
    /// Active task fill.
    pub active: Rgb,
    /// Critical task fill.
    pub critical: Rgb,
    /// Palette for series (pie slices, sections, branches).
    pub palette: Vec<Rgb>,
    /// Font family for SVG.
    pub font_family: String,
    /// Font size in pixels for SVG.
    pub font_size: f64,
}

impl Theme {
    /// The theme a configuration selects, with its `themeVariables` applied.
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        let mut theme = Self::named(config.theme);
        let var = |name: &str| config.theme_variables.get(name).and_then(|v| Rgb::parse(v));
        if let Some(c) = var("primaryColor") {
            theme.primary = c;
            theme.palette[0] = c;
        }
        if let Some(c) = var("primaryBorderColor") {
            theme.primary_border = c;
        }
        if let Some(c) = var("primaryTextColor") {
            theme.primary_text = c;
            theme.text = c;
        }
        if let Some(c) = var("secondaryColor") {
            theme.secondary = c;
            theme.palette[1] = c;
        }
        if let Some(c) = var("tertiaryColor") {
            theme.tertiary = c;
            theme.palette[2] = c;
        }
        if let Some(c) = var("lineColor") {
            theme.line = c;
        }
        if let Some(c) = var("textColor") {
            theme.text = c;
        }
        if let Some(c) = var("background") {
            theme.background = c;
        }
        if let Some(c) = var("clusterBkg") {
            theme.cluster_fill = c;
        }
        if let Some(c) = var("clusterBorder") {
            theme.cluster_border = c;
        }
        if let Some(c) = var("noteBkgColor") {
            theme.note_fill = c;
        }
        if let Some(c) = var("noteBorderColor") {
            theme.note_border = c;
        }
        if let Some(c) = var("noteTextColor") {
            theme.note_text = c;
        }
        if let Some(c) = var("edgeLabelBackground") {
            theme.edge_label_background = c;
        }
        for index in 0..theme.palette.len() {
            for name in [
                format!("pie{}", index + 1),
                format!("cScale{index}"),
                format!("git{index}"),
            ] {
                if let Some(c) = var(&name) {
                    theme.palette[index] = c;
                }
            }
        }
        if let Some(family) = config.theme_variables.get("fontFamily")
            && family
                .chars()
                .all(|c| c.is_alphanumeric() || " ,-_\"'".contains(c))
        {
            theme.font_family = family.replace(['"', '\''], "");
        }
        if let Some(size) = config
            .theme_variables
            .get("fontSize")
            .and_then(|s| s.trim_end_matches("px").parse::<f64>().ok())
            .or(config.font_size)
        {
            theme.font_size = size.clamp(6.0, 64.0);
        }
        theme
    }

    /// A built-in theme.
    #[must_use]
    #[allow(clippy::too_many_lines)] // Four palettes.
    pub fn named(name: ThemeName) -> Self {
        let palette_from = |base_hue: f64, s: f64, l: f64| -> Vec<Rgb> {
            (0..12)
                .map(|i| hsl(base_hue + f64::from(i) * 30.0 * 5.0 % 360.0, s, l))
                .collect()
        };
        match name {
            ThemeName::Default | ThemeName::Base => Self {
                name,
                background: Rgb::new(255, 255, 255),
                primary: Rgb::new(0xec, 0xec, 0xff),
                primary_border: Rgb::new(0x93, 0x70, 0xdb),
                primary_text: Rgb::new(0x33, 0x33, 0x33),
                secondary: Rgb::new(0xff, 0xff, 0xde),
                tertiary: hsl(80.0, 1.0, 0.9627),
                line: Rgb::new(0x33, 0x33, 0x33),
                text: Rgb::new(0x33, 0x33, 0x33),
                cluster_fill: Rgb::new(0xff, 0xff, 0xde),
                cluster_border: Rgb::new(0xaa, 0xaa, 0x33),
                note_fill: Rgb::new(0xff, 0xf5, 0xad),
                note_border: Rgb::new(0xaa, 0xaa, 0x33),
                note_text: Rgb::new(0x33, 0x33, 0x33),
                edge_label_background: Rgb::new(0xe8, 0xe8, 0xe8),
                activation: Rgb::new(0xf4, 0xf4, 0xf4),
                grid: Rgb::new(0xd3, 0xd3, 0xd3),
                done: Rgb::new(0xd3, 0xd3, 0xd3),
                active: Rgb::new(0xbf, 0xc7, 0xff),
                critical: Rgb::new(0xff, 0x88, 0x88),
                palette: vec![
                    Rgb::new(0xec, 0xec, 0xff),
                    Rgb::new(0xff, 0xff, 0xde),
                    hsl(80.0, 1.0, 0.56),
                    hsl(240.0, 1.0, 0.76),
                    hsl(60.0, 1.0, 0.73),
                    hsl(80.0, 1.0, 0.76),
                    hsl(270.0, 1.0, 0.76),
                    hsl(300.0, 1.0, 0.76),
                    hsl(330.0, 1.0, 0.76),
                    hsl(0.0, 1.0, 0.76),
                    hsl(30.0, 1.0, 0.76),
                    hsl(90.0, 1.0, 0.76),
                ],
                font_family: "trebuchet ms, verdana, arial, sans-serif".into(),
                font_size: 16.0,
            },
            ThemeName::Dark => Self {
                name,
                background: Rgb::new(0x33, 0x33, 0x33),
                primary: Rgb::new(0x1f, 0x20, 0x20),
                primary_border: Rgb::new(0xcc, 0xcc, 0xcc),
                primary_text: Rgb::new(0xe0, 0xdf, 0xdf),
                secondary: Rgb::new(0x5a, 0x5a, 0x5a),
                tertiary: Rgb::new(0x29, 0x29, 0x29),
                line: Rgb::new(0xd3, 0xd3, 0xd3),
                text: Rgb::new(0xcc, 0xcc, 0xcc),
                cluster_fill: Rgb::new(0x30, 0x2f, 0x3d),
                cluster_border: Rgb::new(0xaa, 0xaa, 0xaa),
                note_fill: Rgb::new(0x62, 0x62, 0x62),
                note_border: Rgb::new(0xaa, 0xaa, 0xaa),
                note_text: Rgb::new(0xf9, 0xff, 0xfe),
                edge_label_background: Rgb::new(0x58, 0x58, 0x58),
                activation: Rgb::new(0x55, 0x55, 0x55),
                grid: Rgb::new(0x66, 0x66, 0x66),
                done: Rgb::new(0x7f, 0x7f, 0x7f),
                active: Rgb::new(0x81, 0xb1, 0xdb),
                critical: Rgb::new(0xe8, 0x3e, 0x3e),
                palette: palette_from(220.0, 0.45, 0.35),
                font_family: "trebuchet ms, verdana, arial, sans-serif".into(),
                font_size: 16.0,
            },
            ThemeName::Neutral => Self {
                name,
                background: Rgb::new(255, 255, 255),
                primary: Rgb::new(0xee, 0xee, 0xee),
                primary_border: Rgb::new(0x99, 0x99, 0x99),
                primary_text: Rgb::new(0x33, 0x33, 0x33),
                secondary: Rgb::new(0xdd, 0xdd, 0xdd),
                tertiary: Rgb::new(0xf4, 0xf4, 0xf4),
                line: Rgb::new(0x66, 0x66, 0x66),
                text: Rgb::new(0x33, 0x33, 0x33),
                cluster_fill: Rgb::new(0xf4, 0xf4, 0xf4),
                cluster_border: Rgb::new(0x99, 0x99, 0x99),
                note_fill: Rgb::new(0x66, 0x66, 0x66),
                note_border: Rgb::new(0x99, 0x99, 0x99),
                note_text: Rgb::new(0xff, 0xff, 0xff),
                edge_label_background: Rgb::new(0xff, 0xff, 0xff),
                activation: Rgb::new(0xe6, 0xe6, 0xe6),
                grid: Rgb::new(0xd3, 0xd3, 0xd3),
                done: Rgb::new(0xbb, 0xbb, 0xbb),
                active: Rgb::new(0x80, 0x80, 0x80),
                critical: Rgb::new(0xd4, 0x2f, 0x2f),
                palette: (0..12)
                    .map(|i| {
                        let level = u8::try_from(0x30 + i * 0x10).unwrap_or(0xf0);
                        Rgb::new(level, level, level)
                    })
                    .collect(),
                font_family: "trebuchet ms, verdana, arial, sans-serif".into(),
                font_size: 16.0,
            },
            ThemeName::Forest => Self {
                name,
                background: Rgb::new(255, 255, 255),
                primary: Rgb::new(0xcd, 0xe4, 0x98),
                primary_border: Rgb::new(0x13, 0x54, 0x0c),
                primary_text: Rgb::new(0, 0, 0),
                secondary: Rgb::new(0xcd, 0xff, 0xb2),
                tertiary: hsl(103.0, 0.75, 0.95),
                line: Rgb::new(0x00, 0x80, 0x00),
                text: Rgb::new(0, 0, 0),
                cluster_fill: Rgb::new(0xcd, 0xff, 0xb2),
                cluster_border: Rgb::new(0x6e, 0xaa, 0x49),
                note_fill: Rgb::new(0xff, 0xf5, 0xad),
                note_border: Rgb::new(0x6e, 0xaa, 0x49),
                note_text: Rgb::new(0, 0, 0),
                edge_label_background: Rgb::new(0xe8, 0xe8, 0xe8),
                activation: Rgb::new(0xe8, 0xf5, 0xd0),
                grid: Rgb::new(0xd3, 0xd3, 0xd3),
                done: Rgb::new(0xc0, 0xc0, 0xc0),
                active: Rgb::new(0x6e, 0xaa, 0x49),
                critical: Rgb::new(0xff, 0x88, 0x88),
                palette: (0..12)
                    .map(|i| hsl(f64::from(i).mul_add(23.0, 78.0), 0.55, 0.62))
                    .collect(),
                font_family: "trebuchet ms, verdana, arial, sans-serif".into(),
                font_size: 16.0,
            },
        }
    }

    /// Whether the background is dark.
    #[must_use]
    pub fn is_dark(&self) -> bool {
        self.background.luminance() < 0.5
    }

    /// Palette colour `index` (wrapping).
    #[must_use]
    pub fn series(&self, index: u8) -> Rgb {
        self.palette[usize::from(index) % self.palette.len()]
    }

    /// Text colour readable on `fill`.
    #[must_use]
    pub fn text_on(&self, fill: Rgb) -> Rgb {
        if fill.luminance() > 0.55 {
            Rgb::new(0x22, 0x22, 0x22)
        } else {
            Rgb::new(0xf5, 0xf5, 0xf5)
        }
    }

    /// Colours for a role.
    #[must_use]
    #[allow(clippy::match_same_arms)] // One arm per role reads as a palette table.
    pub fn role(&self, role: Role) -> RoleColors {
        let c = |fill: Option<Rgb>, stroke: Rgb, text: Rgb| RoleColors { fill, stroke, text };
        match role {
            Role::Node | Role::Actor => {
                c(Some(self.primary), self.primary_border, self.primary_text)
            }
            Role::Cluster => c(Some(self.cluster_fill), self.cluster_border, self.text),
            Role::Edge | Role::Lifeline | Role::Axis => c(None, self.line, self.text),
            Role::EdgeLabel => c(Some(self.edge_label_background), self.line, self.text),
            Role::Note => c(Some(self.note_fill), self.note_border, self.note_text),
            Role::Activation => c(Some(self.activation), self.primary_border, self.text),
            Role::Frame => c(None, self.primary_border, self.text),
            Role::FrameLabel => c(Some(self.primary), self.primary_border, self.primary_text),
            Role::SequenceNumber => c(Some(self.line), self.line, self.background),
            Role::Title | Role::Text => c(None, self.text, self.text),
            Role::MutedText => c(
                None,
                self.text.mix(self.background, 0.35),
                self.text.mix(self.background, 0.35),
            ),
            Role::Grid => c(None, self.grid, self.text),
            Role::Terminal => c(Some(self.line), self.line, self.background),
            Role::Series(i) => {
                let fill = self.series(i);
                c(Some(fill), self.primary_border, self.text_on(fill))
            }
            Role::SeriesBackground(i) => {
                let fill = self.series(i).mix(self.background, 0.7);
                c(Some(fill), fill, self.text)
            }
            Role::Task(state) => {
                let (fill, stroke) = match state {
                    TaskState::Normal => (
                        self.primary_border.mix(self.background, 0.35),
                        self.primary_border,
                    ),
                    TaskState::Active => (self.active, self.primary_border),
                    TaskState::Done => (self.done, self.done.mix(self.text, 0.4)),
                    TaskState::Critical => (self.critical, self.critical.mix(self.text, 0.4)),
                    TaskState::CriticalActive => (self.active, self.critical),
                    TaskState::CriticalDone => (self.done, self.critical),
                };
                c(Some(fill), stroke, self.text_on(fill))
            }
            Role::Highlight => c(None, self.critical, self.critical),
        }
    }
}
