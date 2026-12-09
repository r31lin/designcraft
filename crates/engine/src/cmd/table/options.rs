use super::cell::StrokeEdit;
use super::target::{color_param, edit_table, target};
use super::{AltFills, Result, Session, Value, bad, f64_or, json};

fn parse_alt(v: &Value) -> Option<AltFills> {
    if v.is_null() {
        return None;
    }
    let d = AltFills::default();
    Some(AltFills {
        first: v.get("first").and_then(Value::as_u64).map_or(d.first, |x| u32::try_from(x).unwrap_or(u32::MAX)),
        first_color: color_param(v, "firstColor").unwrap_or(d.first_color),
        first_tint: v.get("firstTint").and_then(Value::as_f64).map_or(d.first_tint, |x| x as f32),
        next: v.get("next").and_then(Value::as_u64).map_or(d.next, |x| u32::try_from(x).unwrap_or(u32::MAX)),
        next_color: color_param(v, "nextColor").unwrap_or(d.next_color),
        next_tint: v.get("nextTint").and_then(Value::as_f64).map_or(d.next_tint, |x| x as f32),
        skip_first: v.get("skipFirst").and_then(Value::as_u64).map_or(0, |x| u32::try_from(x).unwrap_or(u32::MAX)),
        skip_last: v.get("skipLast").and_then(Value::as_u64).map_or(0, |x| u32::try_from(x).unwrap_or(u32::MAX)),
    })
}

pub(super) fn options(s: &mut Session, p: &Value) -> Result<Value> {
    let g = target(s, p, "table.options")?;
    let border = match p.get("border").filter(|v| !v.is_null()) {
        Some(b) => Some(StrokeEdit::parse(&s.doc()?.doc, b, "table.options")?),
        None => None,
    };
    let p = p.clone();
    edit_table(s, &g, "table.options", |t| {
        let o = &mut t.options;
        if let Some(v) = p.get("direction") {
            o.direction = serde_json::from_value(v.clone()).map_err(|e| bad("table.options", e.to_string()))?;
        }
        if let Some(b) = &border {
            o.border = b.apply(o.border.clone());
            o.borders = Default::default();
        }
        o.space_before = f64_or(&p, "spaceBefore", o.space_before);
        o.space_after = f64_or(&p, "spaceAfter", o.space_after);
        if let Some(b) = p.get("repeatHeader").and_then(Value::as_bool) {
            o.repeat_header = b;
        }
        if let Some(b) = p.get("repeatFooter").and_then(Value::as_bool) {
            o.repeat_footer = b;
        }
        if let Some(v) = p.get("altRows") {
            o.alt_rows = parse_alt(v);
        }
        if let Some(v) = p.get("altCols") {
            o.alt_cols = parse_alt(v);
        }
        // At most 100 of each, as in `table.insert`: the rows the table lacks are added below.
        let h = p.get("headerRows").and_then(Value::as_u64).map(|v| v.min(100) as usize);
        let f = p.get("footerRows").and_then(Value::as_u64).map(|v| v.min(100) as usize);
        if h.is_some() || f.is_some() {
            let (h, f) = (h.unwrap_or(t.header_rows()), f.unwrap_or(t.footer_rows()));
            // Add rows when there aren't enough for the requested header/footer plus one body row.
            let need = h + f + 1;
            if t.nrows() < need {
                let at = t.nrows();
                t.insert_rows(at, need - at);
            }
            t.set_header_footer(h, f);
        }
        Ok(json!({"options": t.options}))
    })
}

pub(super) fn get(s: &mut Session, p: &Value) -> Result<Value> {
    let g = target(s, p, "table.get")?;
    let st = s.doc()?;
    let t = st.doc.story(g.story).and_then(|x| x.tables.get(&g.table)).ok_or_else(|| bad("table.get", "no table"))?;
    // The cells as composed in the story's frames: whether their text fits, and lines wider than the cell (text that
    // may not break, set past its edge). Null for a cell that is not composed (its table in the story's overset text).
    let cs = s.cache.get(&st.doc, g.story, None);
    let composed = |r: usize, c: usize| designcraft_compose::table::find_cell(&cs, g.table, r, c).map(|(_, _, pc)| pc);
    // The least free width beside the table in the text columns it stands in.
    let room = cs.frames.iter().flat_map(|f| f.tables.iter()).filter(|f| f.table == g.table).map(|f| f.room).reduce(f64::min);
    // Where the table stands: one entry per fragment, with its frame, the free width beside it there and how its
    // columns were scaled to the text column it starts in (1: at their own widths).
    let natural = t.width();
    let fragments: Vec<Value> = cs
        .frames
        .iter()
        .flat_map(|f| f.tables.iter().filter(|x| x.table == g.table).map(move |x| (f.frame, x)))
        .map(|(frame, x)| {
            json!({"frame": frame.0, "column": x.column, "room": x.room,
            "scale": if natural > 0.0 { x.rect.width() / natural } else { 1.0 },
            "rows": x.rows.iter().map(|r| r.0).collect::<Vec<_>>()})
        })
        .collect();
    let mut out = json!({
        "story": g.story.0, "table": g.table, "anchor": st.doc.story(g.story).and_then(|x| x.table_anchor(g.table)),
        "rows": t.rows, "columns": t.columns, "headerRows": t.header_rows(), "footerRows": t.footer_rows(),
        "options": t.options, "range": g.range, "style": t.style, "room": room, "fragments": fragments,
    });
    if p.get("cells").and_then(Value::as_bool) != Some(false) {
        let owners = t.owners();
        // `row`/`rows`/`col`/`cols` given: only the cells in that range (a merged cell when it reaches into it), so
        // reading back one cell after an edit does not return the whole table.
        let ranged = ["rows", "row", "cols", "col"].iter().any(|k| p.get(*k).is_some_and(|v| !v.is_null()));
        let want = g.range;
        let cells: Vec<Value> = (0..t.nrows())
            .flat_map(|r| (0..t.ncols()).map(move |c| (r, c)))
            .filter(|&(r, c)| owners[r * t.ncols() + c] == (r, c))
            .filter_map(|(r, c)| {
                let cell = t.cell(r, c)?;
                let (row_end, col_end) = (r + cell.row_span.max(1) as usize - 1, c + cell.col_span.max(1) as usize - 1);
                if ranged && (row_end < want.r0 || r > want.r1 || col_end < want.c0 || c > want.c1) {
                    return None;
                }
                let placed = composed(r, c);
                let too_wide: Option<Vec<[usize; 2]>> = placed.map(|pc| {
                    pc.text.frames.iter().flat_map(|f| f.lines.iter()).filter(|l| l.end_x > l.x1 + 0.5).map(|l| [l.range.start, l.range.end]).collect()
                });
                Some(json!({"row": r, "col": c, "rowSpan": cell.row_span, "colSpan": cell.col_span, "text": cell.text.text, "fill": cell.fill,
                    "insets": cell.insets, "vj": cell.vj, "firstBaseline": cell.first_baseline, "firstBaselineMin": cell.first_baseline_min, "rotation": cell.rotation, "style": cell.style, "diagonal": cell.diagonal,
                    "overset": placed.map(|pc| pc.overset), "tooWide": too_wide,
                    "lines": placed.map(|pc| pc.text.frames.iter().map(|f| f.lines.len()).sum::<usize>()),
                    "height": placed.map(|pc| pc.rect.height())}))
            })
            .collect();
        out["cells"] = json!(cells);
    }
    Ok(out)
}
