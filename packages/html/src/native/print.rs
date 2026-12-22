//! Printed pages (CSS Paged Media 3): each page's content painted to cells, its
//! page-margin boxes (§5) sized and placed as §5.3 does, styled from their rules and painted
//! with it, and, when asked, the page in pixels with its images and page-margin boxes.

use std::collections::BTreeMap;

use bmux_css::page::{MarginBox, PageBox, margin_box_rects, margin_text};
use bmux_layout::boxtree::BoxTree;
use bmux_layout::geom::{AvailableSpace, Rect, Size};
use bmux_layout::snap::CellSize;
use bmux_layout::tree::{FragmentTree, ScrollState};
use bmux_paint::raster::Decoration;

use super::{IslandMap, NativePage, cells_of, paint};
use crate::models::{
    BorderEdge, CellPoint, CellRect, ComputedStyle, IslandId, LayoutBox, LayoutSnapshot, LineStyle,
    NodeId, PixelSize, RasterImage, Rgba, TextCluster, TextRun, TextRunKind, TextStyle,
};
use crate::snapshot::{DEFAULT_BAND_ROWS, index_bands};

/// A printed page's paint, kept for drawing it in pixels once its images are drawn.
pub(super) struct PrintedPaint {
    list: bmux_paint::DisplayList,
    tree: FragmentTree,
    decorations: Vec<Decoration>,
}

/// One page-margin box laid out: its rectangle (CSS px), its lines of text with their
/// origins, and its styles.
struct LaidMarginBox {
    rect: (f32, f32, f32, f32),
    lines: Vec<(String, f32, f32)>,
    style: TextStyle,
    background: Option<Rgba>,
    border: [f32; 4],
    border_color: Option<Rgba>,
}

const fn rgba([r, g, b, a]: [u8; 4]) -> Rgba {
    Rgba::new(r, g, b, a)
}

/// `text` wrapped at spaces into lines of at most `columns` characters (a longer word is cut).
fn wrap(text: &str, columns: usize) -> Vec<String> {
    let columns = columns.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split(' ').filter(|w| !w.is_empty()) {
        let width = line.chars().count();
        if width > 0 && width + 1 + word.chars().count() > columns {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
        while line.chars().count() > columns {
            let cut: String = line.chars().take(columns).collect();
            line = line.chars().skip(columns).collect();
            lines.push(cut);
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// Whether a margin box sits on the page's left or right side (its size runs down the side).
const fn on_vertical_side(b: &MarginBox) -> bool {
    use bmux_css::page::MarginBoxKind as K;
    matches!(
        b.kind,
        K::LeftTop | K::LeftMiddle | K::LeftBottom | K::RightTop | K::RightMiddle | K::RightBottom
    )
}

/// The page-margin boxes of `page` (page `number` of `count`) laid out on cells of `cell`
/// (text advances one cell per character, lines are one cell tall).
fn lay_margin_boxes(
    page: &PageBox,
    number: usize,
    count: usize,
    cell: CellSize,
) -> Vec<LaidMarginBox> {
    let text_of =
        |b: &MarginBox| margin_text(b.content.as_deref().unwrap_or_default(), number, count);
    #[allow(clippy::cast_precision_loss)]
    // Character counts are small.
    let measure = |b: &MarginBox| {
        let insets = b.style.insets();
        if on_vertical_side(b) {
            let size = cell.height + insets[0] + insets[2];
            return (size, size);
        }
        let text = text_of(b);
        let longest = text
            .split(' ')
            .map(|w| w.chars().count())
            .max()
            .unwrap_or(0);
        let pad = insets[1] + insets[3];
        (
            (longest as f32).mul_add(cell.width, pad),
            (text.chars().count() as f32).mul_add(cell.width, pad),
        )
    };
    let rects = margin_box_rects(page, &measure);
    page.margin_boxes
        .iter()
        .zip(rects)
        .map(|(b, rect)| lay_margin_box(b, rect, &text_of(b), cell))
        .collect()
}

/// One page-margin box's text in its content box: wrapped, aligned and vertically placed.
fn lay_margin_box(
    b: &MarginBox,
    rect: (f32, f32, f32, f32),
    text: &str,
    cell: CellSize,
) -> LaidMarginBox {
    let insets = b.style.insets();
    let content = (
        rect.0 + insets[3],
        rect.1 + insets[0],
        (rect.2 - insets[1] - insets[3]).max(0.0),
        (rect.3 - insets[0] - insets[2]).max(0.0),
    );
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Box sizes are a few hundred px.
    let (columns, rows) = (
        (content.2 / cell.width).floor().max(1.0) as usize,
        (content.3 / cell.height).floor().max(1.0) as usize,
    );
    let mut text = wrap(text, columns);
    text.truncate(rows);
    let align = b.style.text_align.unwrap_or_else(|| b.kind.align());
    #[allow(clippy::cast_precision_loss)]
    // Line counts are small.
    let block = text.len() as f32 * cell.height;
    let top = match b.style.vertical_align.unwrap_or(0) {
        v if v < 0 => content.1,
        0 => content.1 + (content.3 - block) / 2.0,
        _ => content.1 + content.3 - block,
    };
    #[allow(clippy::cast_precision_loss)]
    // Line lengths and counts are small.
    let lines = text
        .into_iter()
        .enumerate()
        .map(|(row, line)| {
            let width = line.chars().count() as f32 * cell.width;
            let x = match align {
                a if a < 0 => content.0,
                0 => content.0 + (content.2 - width) / 2.0,
                _ => content.0 + content.2 - width,
            };
            let y = (row as f32).mul_add(cell.height, top);
            (line, x, y)
        })
        .collect();
    LaidMarginBox {
        rect,
        lines,
        style: TextStyle {
            color: b.style.color.map(rgba),
            bold: b.style.bold.unwrap_or(false),
            italic: b.style.italic.unwrap_or(false),
            ..TextStyle::default()
        },
        background: b.style.background.map(rgba),
        border: b.style.border.map(|w| w.unwrap_or(0.0)),
        border_color: b.style.border_color.map(rgba),
    }
}

/// The cell `px` falls in.
fn cell_of(px: f32, size: f32) -> u32 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Page coordinates are far below u32 cells.
    let n = (px / size.max(1.0)).floor().max(0.0) as u32;
    n
}

/// Adds laid-out page-margin boxes to a page's cell snapshot: a box (background and
/// border) and a run per line.
fn paint_margin_cells(snapshot: &mut LayoutSnapshot, boxes: &[LaidMarginBox], cell: CellSize) {
    for laid in boxes {
        let (x, y, w, h) = laid.rect;
        let (col, row) = (cell_of(x, cell.width), cell_of(y, cell.height));
        let edge = |width: f32| BorderEdge {
            line: if width > 0.0 {
                LineStyle::Solid
            } else {
                LineStyle::None
            },
            color: laid.border_color,
        };
        if laid.background.is_some() || laid.border.iter().any(|&b| b > 0.0) {
            let mut style = ComputedStyle {
                background: laid.background,
                ..ComputedStyle::default()
            };
            style.borders.top = edge(laid.border[0]);
            style.borders.right = edge(laid.border[1]);
            style.borders.bottom = edge(laid.border[2]);
            style.borders.left = edge(laid.border[3]);
            snapshot.boxes.push(LayoutBox {
                node: NodeId(0),
                rect: CellRect::new(
                    col,
                    row,
                    cell_of(x + w, cell.width).saturating_sub(col).max(1),
                    cell_of(y + h, cell.height).saturating_sub(row).max(1),
                ),
                style,
                clip: None,
            });
        }
        for (line, lx, ly) in &laid.lines {
            let mut clusters = Vec::new();
            let mut at = 0;
            for (index, c) in line.chars().enumerate() {
                let end = at + u32::try_from(c.len_utf8()).unwrap_or(1);
                clusters.push(TextCluster {
                    offset: u32::try_from(index).unwrap_or(u32::MAX),
                    width: 1,
                    text: at..end,
                });
                at = end;
            }
            snapshot.runs.push(TextRun {
                node: NodeId(0),
                context: NodeId(0),
                origin: CellPoint::new(
                    cell_of(*lx + cell.width / 2.0, cell.width),
                    cell_of(ly + cell.height / 2.0, cell.height),
                ),
                text: line.clone(),
                clusters,
                source: 0..at,
                style: laid.style,
                background: laid.background,
                link: None,
                kind: TextRunKind::Content,
                clip: None,
            });
        }
    }
}

/// Laid-out page-margin boxes as decorations drawn over a page's pixels.
fn decorations(boxes: &[LaidMarginBox], cell: CellSize) -> Vec<Decoration> {
    boxes
        .iter()
        .map(|laid| {
            let (x, y, w, h) = laid.rect;
            Decoration {
                rect: Rect::new(x, y, w, h),
                background: laid.background,
                border_widths: laid.border,
                border_color: laid.border_color,
                // Baselines at 80% of the line (the cell font's ascent).
                text: laid
                    .lines
                    .iter()
                    .map(|(line, lx, ly)| (line.clone(), (*lx, cell.height.mul_add(0.8, *ly))))
                    .collect(),
                font_size: cell.height,
                style: laid.style,
            }
        })
        .collect()
}

impl NativePage {
    /// One laid-out page painted to cells (with its page-margin boxes, `page_box` of page
    /// `count`), and its paint kept for pixels when `keep` (see [`Self::print_raster`]).
    pub(super) fn print_page(
        &mut self,
        page: &bmux_layout::Page,
        boxes: &BoxTree,
        (page_box, count): (Option<&PageBox>, usize),
        cell: CellSize,
        keep: bool,
    ) -> crate::seams::PrintedPage {
        let size = page.spec.size;
        let tree = FragmentTree::new(
            &page.fragment,
            boxes,
            Size::new(
                AvailableSpace::Definite(size.width),
                AvailableSpace::Definite(size.height),
            ),
            &ScrollState::default(),
        );
        let list = bmux_paint::build(
            &tree,
            &paint::PageSource {
                page: &self.native,
                styles: &self.styles,
                assets: &self.assets,
                images: &self.images,
                frames: None,
            },
        );
        let mut snapshot = bmux_paint::cells::project_all(&list, &tree, cell).snapshot;
        let margin_boxes = page_box.map_or_else(Vec::new, |page_box| {
            lay_margin_boxes(page_box, page.index + 1, count, cell)
        });
        paint_margin_cells(&mut snapshot, &margin_boxes, cell);
        snapshot.cols = snapshot.cols.max(cells_of(size.width, cell.width));
        snapshot.rows = snapshot.rows.max(cells_of(size.height, cell.height));
        index_bands(&mut snapshot, DEFAULT_BAND_ROWS);
        if keep {
            self.printed.push(PrintedPaint {
                list,
                tree,
                decorations: decorations(&margin_boxes, cell),
            });
        }
        let m = page.spec.margins;
        crate::seams::PrintedPage {
            index: page.index,
            name: page.name.as_deref().map(str::to_string),
            left: page.left,
            blank: page.blank,
            size: (size.width, size.height),
            margins: [m.top, m.right, m.bottom, m.left],
            snapshot,
            raster: None,
        }
    }

    /// The islands (images, SVG, canvas) of kept page `index` with their pixel sizes at
    /// `scale`.
    pub(super) fn kept_islands(&self, index: usize, scale: f32) -> Vec<(IslandId, PixelSize)> {
        let Some(paint) = self.printed.get(index) else {
            return Vec::new();
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Clamped to a positive pixel count first.
        let pixels = |px: f32| (px * scale).round().clamp(1.0, 16_384.0) as u32;
        paint
            .list
            .items(&paint.tree)
            .filter_map(|(_, item)| match item {
                bmux_paint::DisplayItem::Island(island) => Some((
                    island.island,
                    PixelSize::new(pixels(island.rect.width), pixels(island.rect.height)),
                )),
                _ => None,
            })
            .collect()
    }

    /// Whether a kept page shows `island`.
    pub(super) fn printed_shows(&self, island: IslandId) -> bool {
        self.printed.iter().any(|paint| {
            paint.list.nodes.iter().flat_map(|node| &node.items).any(
                |item| matches!(item, bmux_paint::DisplayItem::Island(found) if found.island == island),
            )
        })
    }

    /// Kept page `index` in pixels at `scale`, with `islands`' pixels and its page-margin
    /// boxes.
    pub(super) fn print_raster(
        &self,
        index: usize,
        scale: f32,
        islands: &BTreeMap<IslandId, RasterImage>,
    ) -> Option<RasterImage> {
        let paint = self.printed.get(index)?;
        let options = bmux_paint::raster::RasterOptions {
            scale,
            background: Rgba::new(255, 255, 255, 255),
            foreground: Rgba::new(0, 0, 0, 255),
            ..bmux_paint::raster::RasterOptions::default()
        };
        let pixmap = bmux_paint::raster::rasterize_decorated(
            &paint.list,
            &paint.tree,
            &options,
            &IslandMap(islands),
            &paint.decorations,
        );
        Some(RasterImage {
            size: PixelSize::new(
                u32::try_from(pixmap.width).unwrap_or(u32::MAX),
                u32::try_from(pixmap.height).unwrap_or(u32::MAX),
            ),
            rgba: pixmap.to_straight().into(),
        })
    }
}
