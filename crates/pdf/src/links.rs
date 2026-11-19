//! Interactive PDF: hyperlink annotations (frames and text ranges → URLs, e-mail, pages) and the
//! bookmark outline.

use craft_pdf::write::backend as krilla;
use designcraft_doc::{Bookmark, Document, HyperlinkDest, HyperlinkSource, SpreadRef};
use designcraft_geom::{Affine, Rect};
use krilla::action::{Action, LinkAction};
use krilla::annotation::{Annotation, LinkAnnotation, Target};
use krilla::destination::XyzDestination;
use krilla::outline::{Outline, OutlineNode};

use crate::export::Sheet;

/// A URL a PDF link annotation may carry. Only ordinary web and mail schemes are written; a
/// `javascript:`, `data:`, `file:` or custom scheme is left out rather than embedded in the PDF
/// (audit: DesignCraft #4).
fn allowed_link(url: &str) -> Option<&str> {
    designcraft_doc::is_safe_link_url(url).then_some(url)
}

/// Index of the output sheet showing absolute page `abs`.
pub(crate) fn sheet_of_page(doc: &Document, sheets: &[Sheet], abs: usize) -> Option<usize> {
    let (si, pi) = doc.page_loc(abs)?;
    let page = doc.spreads.get(si)?.pages.get(pi)?.bounds();
    sheets.iter().position(|s| s.spread == si && s.trim.x0 <= page.center().x && page.center().x <= s.trim.x1)
}

/// The rectangles of the lines of `frame` (a story's or a cell's composed text) that show bytes
/// `start..end`, mapped by `m`.
fn line_rects(
    lines: &[designcraft_compose::Line],
    styles: &[designcraft_compose::RunStyle],
    start: usize,
    end: usize,
    m: Affine,
    out: &mut Vec<Rect>,
) {
    for l in lines {
        if l.range.end <= start || l.range.start >= end {
            continue;
        }
        // Every glyph the source's characters produced, not only the ones that own their bytes:
        // the glyphs of generated text (a cross-reference's) all point at the one marker
        // character, and only the first of them owns it (#1446). A list's bullet or number and
        // the zero-length glyphs that are not generated text (kenten, ruby, kashidas, tab
        // leaders, a cluster's later glyphs) are left out: they sit over or inside text counted
        // already, or outside the link.
        for (x0, x1) in visual_link_spans(l.glyphs.iter().filter_map(|g| {
            if g.list_label || (g.len == 0 && g.generated_text.is_none()) {
                return None;
            }
            let stacked = styles.get(g.style as usize).is_some_and(|style| style.warichu);
            Some((link_row(stacked, g.y), g.x, g.x + g.adv, g.byte >= start && g.byte < end))
        })) {
            out.push(m.transform_rect_bbox(Rect::new(x0, l.baseline - l.ascent, x1, l.baseline + l.descent)));
        }
    }
}

/// The rectangles of bytes `start..end` of the text in the cell that `cells` leads to, in the
/// composed text `ft` (frame matrix `m`): every fragment of the table that shows the cell.
fn cell_rects(ft: &designcraft_compose::FrameText, cells: &[designcraft_doc::CellAddr], start: usize, end: usize, m: Affine, out: &mut Vec<Rect>) {
    // A cell's text is composed on its own, with its own run styles.
    let Some((first, rest)) = cells.split_first() else { return };
    for tf in ft.tables.iter().filter(|t| t.table == first.table) {
        let Some(cell) = tf.cell(first.row, first.col) else { continue };
        let Some(inner) = cell.text.frames.first() else { continue };
        let cm = m * cell.text_xf();
        if rest.is_empty() {
            line_rects(&inner.lines, &cell.text.styles, start, end, cm, out);
        } else {
            cell_rects(inner, rest, start, end, cm, out);
        }
    }
}

/// The rectangle of anchored item `id` in the composed text `ft` (frame matrix `m`), also when it
/// sits in a table cell: an anchored item is not on the spread itself, so it is found where its
/// story places it.
fn anchored_rects(ft: &designcraft_compose::FrameText, id: designcraft_doc::ItemId, m: Affine, out: &mut Vec<Rect>) {
    fn holds(it: &designcraft_doc::Item, id: designcraft_doc::ItemId) -> bool {
        it.id == id || it.children().iter().any(|c| holds(c, id))
    }
    for o in &ft.objects {
        if holds(&o.object.item, id) {
            out.push(m.transform_rect_bbox(Rect::new(o.origin.x, o.origin.y, o.origin.x + o.size.0, o.origin.y + o.size.1)));
        }
    }
    for tf in &ft.tables {
        for cell in &tf.cells {
            if let Some(inner) = cell.text.frames.first() {
                anchored_rects(inner, id, m * cell.text_xf(), out);
            }
        }
    }
}

/// The parent pages' items that the pages of spread `si` show, with everything inside them: each
/// with the transform of what holds it (the move onto the page included) and the page showing it.
fn parent_items_on(doc: &Document, si: usize) -> Vec<(Affine, &designcraft_doc::Item, usize)> {
    let Some(sp) = doc.spreads.get(si) else { return Vec::new() };
    let first = doc.first_page_of_spread(si);
    let mut out = Vec::new();
    for pi in 0..sp.pages.len() {
        let mut stack: Vec<(Affine, &designcraft_doc::Item)> =
            crate::export::shown_parent_items(doc, si, pi).into_iter().map(|(xf, it)| (xf, &**it)).collect();
        while let Some((xf, it)) = stack.pop() {
            if it.hidden || it.nonprinting {
                continue;
            }
            stack.extend(it.shown_children().map(|c| (xf * it.xf, &**c)));
            out.push((xf, it, first + pi));
        }
    }
    out
}

/// What spread `si` shows, put together once for all its links: the composed text of every frame
/// on it with the frame's matrix -- the spread's own frames and the parent pages' frames its pages
/// show (composed for that page, as they are drawn) -- and the parent pages' items.
struct Shown<'a> {
    parents: Vec<(Affine, &'a designcraft_doc::Item, usize)>,
    frames: Vec<(designcraft_doc::StoryId, std::sync::Arc<designcraft_compose::ComposedStory>, usize, Affine)>,
}

impl<'a> Shown<'a> {
    fn new(doc: &'a Document, cache: &designcraft_compose::Cache, si: usize) -> Self {
        let parents = parent_items_on(doc, si);
        let mut frames = Vec::new();
        for (&sid, st) in &doc.stories {
            // Only stories with a frame on this spread or on a parent page it shows are composed.
            let here = st.frames.iter().any(|f| doc.find(*f).is_some_and(|loc| loc.spread == SpreadRef::Doc(si)));
            if here {
                let cs = cache.get(doc, sid, None);
                for (i, ft) in cs.frames.iter().enumerate() {
                    let (Some(loc), Some(it)) = (doc.find(ft.frame), doc.item(ft.frame)) else { continue };
                    if loc.spread == SpreadRef::Doc(si) {
                        frames.push((sid, cs.clone(), i, doc.parent_xf(&loc) * doc.text_xf(it)));
                    }
                }
            }
            for (xf, it, page) in parents.iter().filter(|(_, it, _)| st.frames.contains(&it.id)) {
                let cs = cache.get(doc, sid, Some(*page));
                if let Some(i) = cs.frames.iter().position(|ft| ft.frame == it.id) {
                    frames.push((sid, cs.clone(), i, *xf * doc.text_xf(it)));
                }
            }
        }
        // Text frames anchored in the text shown here (also in its table cells and footnotes, and
        // inside groups) are not on the spread themselves: their text is found where the text
        // that holds them places them, as it is drawn.
        let mut seen = std::collections::HashSet::new();
        let mut at = 0;
        while at < frames.len() && frames.len() < 100_000 {
            let (_, cs, i, m) = frames[at].clone();
            at += 1;
            let mut pending = vec![(&cs.frames[i], m)];
            let mut items: Vec<(std::sync::Arc<designcraft_doc::AnchoredObject>, Affine)> = Vec::new();
            while let Some((ft, xf)) = pending.pop() {
                items.extend(ft.objects.iter().map(|o| (o.object.clone(), xf * Affine::translate(o.origin.to_vec2()))));
                for note in &ft.notes {
                    if let Some(inner) = note.text.frames.first() {
                        pending.push((inner, xf * Affine::translate(note.origin.to_vec2())));
                    }
                }
                for cell in ft.tables.iter().flat_map(|t| &t.cells) {
                    if let Some(inner) = cell.text.frames.first() {
                        pending.push((inner, xf * cell.text_xf()));
                    }
                }
            }
            for (object, xf) in items {
                let mut stack: Vec<(&designcraft_doc::Item, Affine)> = vec![(&object.item, xf)];
                while let Some((it, parent)) = stack.pop() {
                    if it.hidden || it.nonprinting {
                        continue;
                    }
                    if let Some(tf) = it.text_frame()
                        && seen.insert(it.id)
                    {
                        let inner = cache.get(doc, tf.story, None);
                        if let Some(k) = inner.frames.iter().position(|ft| ft.frame == it.id) {
                            frames.push((tf.story, inner.clone(), k, parent * doc.text_xf(it)));
                        }
                    }
                    stack.extend(it.shown_children().map(|c| (&**c, parent * it.xf)));
                }
            }
        }
        Shown { parents, frames }
    }

    /// The composed frames of `story` (or of every story), each with its frame matrix.
    fn frames_on(
        &self,
        story: Option<designcraft_doc::StoryId>,
        mut f: impl FnMut(&designcraft_compose::FrameText, &[designcraft_compose::RunStyle], Affine),
    ) {
        for (sid, cs, i, m) in &self.frames {
            if story.is_none_or(|s| s == *sid) {
                f(&cs.frames[*i], &cs.styles, *m);
            }
        }
    }
}

/// Spread-space rectangles covered by a hyperlink source on spread `si`.
fn source_rects(doc: &Document, shown: &Shown, src: &HyperlinkSource, si: usize) -> Vec<Rect> {
    match src {
        HyperlinkSource::Item { id } => match (doc.find(*id), doc.item(*id)) {
            (Some(loc), Some(it)) if loc.spread == SpreadRef::Doc(si) => vec![doc.parent_xf(&loc).transform_rect_bbox(it.bounds())],
            // On a parent page: linked on every page of the spread that shows it.
            (Some(_), _) => shown.parents.iter().filter(|(_, it, _)| it.id == *id).map(|(xf, it, _)| xf.transform_rect_bbox(it.bounds())).collect(),
            // Not on a spread: an anchored item, found in the text that places it.
            (None, _) => {
                let mut out = Vec::new();
                shown.frames_on(None, |ft, _, m| anchored_rects(ft, *id, m, &mut out));
                out
            }
        },
        HyperlinkSource::CellText { story, cells, start, end } => {
            let mut out = Vec::new();
            shown.frames_on(Some(*story), |ft, _, m| cell_rects(ft, cells, *start, *end, m, &mut out));
            out
        }
        HyperlinkSource::Text { story, start, end } => {
            let mut out = Vec::new();
            shown.frames_on(Some(*story), |ft, styles, m| line_rects(&ft.lines, styles, *start, *end, m, &mut out));
            out
        }
    }
}

/// Selected horizontal spans, split by intervening unselected text, not by empty
/// letter spacing. The composer retains logical glyph order after bidi positioning;
/// sort the positioned text by row and x instead. Separate rows (warichu, for example)
/// must not act as separators for one another. Non-finite or zero-width glyphs cannot
/// define clickable coverage or a visible separator.
fn link_row(stacked: bool, y: f64) -> f64 {
    if stacked { y } else { 0.0 }
}

fn visual_link_spans(glyphs: impl Iterator<Item = (f64, f64, f64, bool)>) -> Vec<(f64, f64)> {
    let mut glyphs: Vec<_> = glyphs.filter(|(y, x0, x1, _)| y.is_finite() && x0.is_finite() && x1.is_finite() && x1 > x0).collect();
    glyphs.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    let mut out = Vec::new();
    let mut first = 0;
    while first < glyphs.len() {
        let row = glyphs[first].0;
        let end = first + glyphs[first..].iter().take_while(|g| g.0 == row).count();
        let items = &glyphs[first..end];
        let selected = items.iter().filter(|g| g.3);
        let left = selected.clone().map(|g| g.1).fold(f64::INFINITY, f64::min);
        let right = selected.map(|g| g.2).fold(f64::NEG_INFINITY, f64::max);
        let mut cursor = left;
        // Subtract unselected advances even when they overlap selected glyphs. Prefer
        // a smaller clickable region over assigning another text cluster this link.
        for (_, x0, x1, _) in items.iter().filter(|g| !g.3) {
            if *x1 <= cursor || *x0 >= right {
                continue;
            }
            if *x0 > cursor {
                out.push((cursor, *x0));
            }
            cursor = cursor.max(*x1);
        }
        if cursor < right {
            out.push((cursor, right));
        }
        first = end;
    }
    out
}

#[cfg(test)]
mod visual_link_tests {
    use super::{link_row, visual_link_spans};

    #[test]
    fn bidi_selection_does_not_cover_intervening_unselected_text() {
        // Logical order differs from visual order: selected Hebrew at the right,
        // then a selected digit at the left, with unselected digits between them.
        let glyphs = [(0.0, 30.0, 40.0, true), (0.0, 0.0, 10.0, true), (0.0, 10.0, 20.0, false), (0.0, 20.0, 30.0, false)];
        assert_eq!(visual_link_spans(glyphs.into_iter()), [(0.0, 10.0), (30.0, 40.0)]);
    }

    #[test]
    fn letter_spacing_and_zero_width_marks_do_not_split_selected_text() {
        let glyphs = [(0.0, 0.0, 10.0, true), (0.0, 12.0, 22.0, true), (0.0, 11.0, 11.0, false)];
        assert_eq!(visual_link_spans(glyphs.into_iter()), [(0.0, 22.0)]);
    }

    #[test]
    fn baseline_shifted_unselected_text_is_still_a_separator() {
        let glyphs = [(link_row(false, 0.0), 0.0, 10.0, true), (link_row(false, -5.0), 10.0, 20.0, false), (link_row(false, 0.0), 20.0, 30.0, true)];
        assert_eq!(visual_link_spans(glyphs.into_iter()), [(0.0, 10.0), (20.0, 30.0)]);
    }

    #[test]
    fn overlapping_unselected_advance_is_not_clickable() {
        let glyphs = [(0.0, 0.0, 20.0, true), (0.0, 10.0, 15.0, false), (0.0, 15.0, 25.0, true)];
        assert_eq!(visual_link_spans(glyphs.into_iter()), [(0.0, 10.0), (15.0, 25.0)]);
    }

    #[test]
    fn another_text_row_is_not_a_separator() {
        let glyphs = [(0.0, 0.0, 10.0, true), (0.0, 20.0, 30.0, true), (link_row(true, 5.0), 10.0, 20.0, false)];
        assert_eq!(visual_link_spans(glyphs.into_iter()), [(0.0, 30.0)]);
    }
}

/// Link annotations for the sheet at `idx`.
pub(crate) fn annotations(doc: &Document, cache: &designcraft_compose::Cache, sheets: &[Sheet], idx: usize) -> Vec<Annotation> {
    let sh = &sheets[idx];
    let mut out = Vec::new();
    let shown = Shown::new(doc, cache, sh.spread);
    for h in &doc.hyperlinks {
        for r in source_rects(doc, &shown, &h.source, sh.spread) {
            let r = r.intersect(sh.bleed);
            if r.width() <= 0.0 || r.height() <= 0.0 {
                continue;
            }
            let rect = krilla::geom::Rect::from_ltrb(
                (r.x0 - sh.media.x0) as f32,
                (r.y0 - sh.media.y0) as f32,
                (r.x1 - sh.media.x0) as f32,
                (r.y1 - sh.media.y0) as f32,
            );
            let Some(rect) = rect else { continue };
            let target = match &h.dest {
                HyperlinkDest::Url(u) => match allowed_link(u) {
                    Some(u) => Target::Action(Action::Link(LinkAction::new(u.to_string()))),
                    None => continue,
                },
                HyperlinkDest::Email(e) => Target::Action(Action::Link(LinkAction::new(format!("mailto:{e}")))),
                HyperlinkDest::Page(p) => match sheet_of_page(doc, sheets, *p) {
                    Some(i) => Target::Destination(XyzDestination::new(i, krilla::geom::Point::from_xy(0.0, 0.0)).into()),
                    None => continue,
                },
                // The page the anchor's text has landed on, as a cross-reference resolves it.
                HyperlinkDest::Anchor(a) => match cache.xref_index(doc).page_index(*a).and_then(|p| sheet_of_page(doc, sheets, p)) {
                    Some(i) => Target::Destination(XyzDestination::new(i, krilla::geom::Point::from_xy(0.0, 0.0)).into()),
                    None => continue,
                },
            };
            out.push(Annotation::new_link(LinkAnnotation::new(rect, target), Some(h.name.clone())));
        }
    }
    // Buttons: their bounds act on release.
    let here = doc.spreads.get(sh.spread).and_then(|sp| {
        let first = doc.spreads[..sh.spread].iter().map(|s| s.pages.len()).sum::<usize>();
        sp.pages.iter().position(|p| p.bounds().intersect(sh.trim).area() > 0.0).map(|i| first + i)
    });
    for (xf, it) in crate::export::exported_items(doc, sh.spread) {
        let Some(action) = &it.button else { continue };
        let r = xf.transform_rect_bbox(it.bounds()).intersect(sh.bleed);
        let rect = krilla::geom::Rect::from_ltrb(
            (r.x0 - sh.media.x0) as f32,
            (r.y0 - sh.media.y0) as f32,
            (r.x1 - sh.media.x0) as f32,
            (r.y1 - sh.media.y0) as f32,
        );
        let Some(rect) = rect.filter(|_| r.width() > 0.0 && r.height() > 0.0) else { continue };
        use designcraft_doc::ButtonAction as B;
        let total = doc.page_count();
        let page = match action {
            B::GoToUrl { url } => {
                let Some(url) = allowed_link(url) else { continue };
                out.push(Annotation::new_link(
                    LinkAnnotation::new(rect, Target::Action(Action::Link(LinkAction::new(url.to_string())))),
                    Some(it.name.clone()),
                ));
                continue;
            }
            B::GoToPage { page } => Some(page.to_owned()),
            B::GoToFirstPage => Some(0),
            B::GoToLastPage => total.checked_sub(1),
            B::GoToNextPage => here.map(|h| h + 1).filter(|p| *p < total),
            B::GoToPreviousPage => here.and_then(|h| h.checked_sub(1)),
        };
        let Some(i) = page.and_then(|p| sheet_of_page(doc, sheets, p)) else { continue };
        let target = Target::Destination(XyzDestination::new(i, krilla::geom::Point::from_xy(0.0, 0.0)).into());
        out.push(Annotation::new_link(LinkAnnotation::new(rect, target), Some(it.name.clone())));
    }
    // Cross-references link to their destination's page.
    if doc.stories.values().any(|st| !st.xrefs.is_empty()) {
        let index = cache.xref_index(doc);
        for st in doc.stories.values().filter(|st| !st.xrefs.is_empty()) {
            for ((pos, _), x) in st.text.match_indices(designcraft_doc::XREF_MARK).zip(&st.xrefs) {
                let Some(i) = index.page_index(x.target).and_then(|p| sheet_of_page(doc, sheets, p)) else { continue };
                let src = HyperlinkSource::Text { story: st.id, start: pos, end: pos + designcraft_doc::XREF_MARK.len_utf8() };
                for r in source_rects(doc, &shown, &src, sh.spread) {
                    let r = r.intersect(sh.bleed);
                    let rect = krilla::geom::Rect::from_ltrb(
                        (r.x0 - sh.media.x0) as f32,
                        (r.y0 - sh.media.y0) as f32,
                        (r.x1 - sh.media.x0) as f32,
                        (r.y1 - sh.media.y0) as f32,
                    );
                    let Some(rect) = rect.filter(|_| r.width() > 0.0 && r.height() > 0.0) else { continue };
                    let target = Target::Destination(XyzDestination::new(i, krilla::geom::Point::from_xy(0.0, 0.0)).into());
                    out.push(Annotation::new_link(LinkAnnotation::new(rect, target), Some(format!("Cross-reference: {}", x.format))));
                }
            }
        }
    }
    out
}

/// The document outline from the bookmarks (bookmarks to pages that weren't exported are skipped).
pub(crate) fn outline(doc: &Document, sheets: &[Sheet]) -> Option<Outline> {
    fn node(doc: &Document, sheets: &[Sheet], b: &Bookmark) -> Option<OutlineNode> {
        let i = sheet_of_page(doc, sheets, b.page)?;
        let mut n = OutlineNode::new(b.name.clone(), XyzDestination::new(i, krilla::geom::Point::from_xy(0.0, 0.0)));
        for c in &b.children {
            if let Some(cn) = node(doc, sheets, c) {
                n.push_child(cn);
            }
        }
        Some(n)
    }
    if doc.bookmarks.is_empty() {
        return None;
    }
    let mut o = Outline::new();
    for b in &doc.bookmarks {
        if let Some(n) = node(doc, sheets, b) {
            o.push_child(n);
        }
    }
    Some(o)
}

#[cfg(test)]
mod tests {
    use super::allowed_link;

    #[test]
    fn only_web_and_mail_schemes_become_link_annotations() {
        for ok in ["https://example.com", "HTTP://example.com", "mailto:a@b.example"] {
            assert_eq!(allowed_link(ok), Some(ok));
        }
        for bad in [
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "data:text/html,x",
            "file:///etc/passwd",
            "ftp://example.com",
            "vbscript:x",
            "example.com",
            "",
        ] {
            assert_eq!(allowed_link(bad), None, "{bad}");
        }
    }
}
