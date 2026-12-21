//! Page-margin boxes (CSS Paged Media 3 §5) painted onto printed pages: each box's
//! `content` (strings, `counter(page)`, `counter(pages)`) as one line of text, aligned in the
//! box as §5.3 places it and centred in its height.

use std::collections::BTreeMap;

use bmux_css::page::{PageBox, margin_text};
use bmux_layout::boxtree::BoxTree;
use bmux_layout::geom::{AvailableSpace, Size};
use bmux_layout::snap::CellSize;
use bmux_layout::tree::{FragmentTree, ScrollState};

use super::{IslandMap, NativePage, cells_of, paint};
use crate::models::{
    CellPoint, LayoutSnapshot, NodeId, PixelSize, RasterImage, Rgba, TextCluster, TextRun,
    TextRunKind,
};
use crate::snapshot::{DEFAULT_BAND_ROWS, index_bands};

impl NativePage {
    /// One laid-out page painted: to cells (with its page-margin boxes, `page_box` of page
    /// `count`), and to pixels at `raster` scale when asked.
    pub(super) fn print_page(
        &self,
        page: &bmux_layout::Page,
        boxes: &BoxTree,
        (page_box, count): (Option<&PageBox>, usize),
        cell: CellSize,
        raster: Option<f32>,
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
            },
        );
        let mut snapshot = bmux_paint::cells::project_all(&list, &tree, cell).snapshot;
        if let Some(page_box) = page_box {
            margin_boxes(&mut snapshot, page_box, page.index + 1, count, cell);
        }
        snapshot.cols = snapshot.cols.max(cells_of(size.width, cell.width));
        snapshot.rows = snapshot.rows.max(cells_of(size.height, cell.height));
        index_bands(&mut snapshot, DEFAULT_BAND_ROWS);
        let raster = raster.map(|scale| {
            let options = bmux_paint::raster::RasterOptions {
                scale,
                background: Rgba::new(255, 255, 255, 255),
                foreground: Rgba::new(0, 0, 0, 255),
                ..bmux_paint::raster::RasterOptions::default()
            };
            let pixmap =
                bmux_paint::raster::rasterize(&list, &tree, &options, &IslandMap(&BTreeMap::new()));
            RasterImage {
                size: PixelSize::new(
                    u32::try_from(pixmap.width).unwrap_or(u32::MAX),
                    u32::try_from(pixmap.height).unwrap_or(u32::MAX),
                ),
                rgba: pixmap.to_straight().into(),
            }
        });
        let m = page.spec.margins;
        crate::seams::PrintedPage {
            index: page.index,
            name: page.name.as_deref().map(str::to_string),
            left: page.left,
            blank: page.blank,
            size: (size.width, size.height),
            margins: [m.top, m.right, m.bottom, m.left],
            snapshot,
            raster,
        }
    }
}

/// Adds the page-margin boxes of `page` (page `number` of `count`) to `snapshot`.
fn margin_boxes(
    snapshot: &mut LayoutSnapshot,
    page: &PageBox,
    number: usize,
    count: usize,
    cell: CellSize,
) {
    for (kind, content) in &page.margin_boxes {
        let text = margin_text(content, number, count);
        let (x, y, width, height) = kind.rect(page.size, page.margins);
        let Some(run) = place(&text, (x, y, width, height), kind.align(), cell) else {
            continue;
        };
        snapshot.runs.push(run);
    }
}

/// `text` as a run in the box `(x, y, width, height)` (CSS px), cut to the box's columns.
fn place(
    text: &str,
    (x, y, width, height): (f32, f32, f32, f32),
    align: i8,
    cell: CellSize,
) -> Option<TextRun> {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Page coordinates are far below u32 cells.
    let cells = |px: f32, size: f32| (px / size.max(1.0)).floor().max(0.0) as u32;
    let first = cells(x, cell.width);
    let columns = cells(x + width, cell.width).saturating_sub(first);
    let row = cells(y + height / 2.0, cell.height);
    let chars: Vec<char> = text.chars().filter(|c| !c.is_control()).collect();
    if columns == 0 || chars.is_empty() || height < cell.height / 2.0 {
        return None;
    }
    let len = u32::try_from(chars.len()).unwrap_or(u32::MAX).min(columns);
    let col = match align {
        a if a < 0 => first,
        0 => first + (columns - len) / 2,
        _ => first + columns - len,
    };
    let text: String = chars.iter().take(len as usize).collect();
    let mut clusters = Vec::with_capacity(len as usize);
    let mut at = 0;
    for (index, c) in text.chars().enumerate() {
        let end = at + u32::try_from(c.len_utf8()).unwrap_or(1);
        clusters.push(TextCluster {
            offset: u32::try_from(index).unwrap_or(u32::MAX),
            width: 1,
            text: at..end,
        });
        at = end;
    }
    Some(TextRun {
        node: NodeId(0),
        context: NodeId(0),
        origin: CellPoint::new(col, row),
        source: 0..at,
        text,
        clusters,
        style: crate::models::TextStyle::default(),
        background: None,
        link: None,
        kind: TextRunKind::Content,
        clip: None,
    })
}
