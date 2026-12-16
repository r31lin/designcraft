use super::caret::story_of;
use super::format::{Target, effective_char_format, format_targets};
use super::{ItemId, Result, Session, StoryId, Value, bad, bool_or, json};

/// Type ▸ Story: the story-wide options (Optical Margin Alignment and its size).
pub(super) fn story_options(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "story.options";
    let on = match p.get("opticalMargin") {
        None => None,
        Some(v) => Some(v.as_bool().ok_or_else(|| bad(CMD, "`opticalMargin` must be a bool"))?),
    };
    let size = match p.get("opticalMarginSize") {
        None => None,
        Some(v) => Some(
            v.as_f64()
                .and_then(designcraft_doc::OpticalMargin::clamp_size)
                .ok_or_else(|| bad(CMD, "`opticalMarginSize` must be a finite number of points"))?,
        ),
    };
    if on.is_none() && size.is_none() {
        return Err(bad(CMD, "nothing to set: give opticalMargin or opticalMarginSize"));
    }
    let explicit = |key| p.get(key).filter(|v| !v.is_null());
    let stories = if explicit("story").is_some() || explicit("frame").is_some() {
        // Explicit targets must not silently fall back to the current selection.
        let doc = &s.doc()?.doc;
        for key in ["story", "frame"] {
            if let Some(value) = explicit(key) {
                let id = value.as_u64().ok_or_else(|| bad(CMD, format!("`{key}` must be an unsigned integer")))?;
                let sid = if key == "story" {
                    StoryId(id)
                } else {
                    let item = doc.item(ItemId(id)).ok_or_else(|| bad(CMD, format!("no such frame {id}")))?;
                    item.text_frame().ok_or_else(|| bad(CMD, format!("frame {id} holds no text")))?.story
                };
                if doc.story(sid).is_none() {
                    return Err(bad(CMD, format!("no such story {}", sid.0)));
                }
            }
        }
        vec![story_of(s, p).ok_or_else(|| bad(CMD, "no such story"))?]
    } else {
        s.doc()?.selected_story_ids()
    };
    if stories.is_empty() {
        return Err(bad(CMD, "no story: select text or a text frame, or give story or frame"));
    }
    s.edit(|d, _| {
        for sid in &stories {
            let st = d.story_mut(*sid).ok_or(designcraft_doc::DocError::NoStory(*sid))?;
            let mut om = st.optical_margin;
            om.on = on.unwrap_or(om.on);
            om.size = size.unwrap_or(om.size);
            if om != st.optical_margin {
                st.optical_margin = om;
                st.rev = st.rev.wrapping_add(1);
            }
        }
        Ok(json!({"stories": stories.len()}))
    })
}

/// Type ▸ Story Direction.
pub(super) fn story_direction(s: &mut Session, p: &Value) -> Result<Value> {
    let vertical = p.get("vertical").and_then(Value::as_bool).ok_or_else(|| bad("type.storyDirection", "missing vertical"))?;
    let stories = s.doc()?.selected_story_ids();
    s.edit(|d, _| {
        set_story_direction(d, &stories, vertical);
        Ok(json!({"stories": stories.len()}))
    })
}

/// Set the direction of `stories` (all their frames turn together).
pub(crate) fn set_story_direction(d: &mut designcraft_doc::Document, stories: &[StoryId], vertical: bool) {
    for sid in stories {
        if let Some(st) = d.story_mut(*sid)
            && st.vertical != vertical
        {
            st.vertical = vertical;
            st.rev = st.rev.wrapping_add(1);
        }
    }
}

/// How much of the selected text `type.selectionAttrs` reports.
pub(super) const SELECTED_TEXT_CHARS: usize = 60;

pub(super) fn selected_text_preview(chars: impl Iterator<Item = char>) -> String {
    chars
        .map(|c| if c.is_control() || c == designcraft_doc::OBJECT_MARK { ' ' } else { c })
        .skip_while(|c| c.is_whitespace())
        .take(SELECTED_TEXT_CHARS)
        .collect()
}

pub(super) fn selection_attrs(s: &mut Session, p: &Value) -> Result<Value> {
    let st = s.doc()?;
    let targets = format_targets(s);
    let Some(Target { story: sid, cell, range: r }) = targets.first().cloned() else { return Ok(Value::Null) };
    let story = st.doc.text_story(sid, cell).ok_or(designcraft_doc::DocError::NoStory(sid))?;
    let pi = story.para_at(r.start);
    let pf = &story.paras[pi];
    let (pp, base) = st.doc.styles.resolve_para(pf);
    let cf = effective_char_format(s, &Target { story: sid, cell, range: r.clone() })?;
    let cp = st.doc.styles.resolve_char(&base, &cf);
    let (style_para, style_chars) = st.doc.styles.resolve_para_style(&pf.style);
    let mut character_base = base.clone();
    let character_style = st.doc.styles.char_style_attrs(&cf.style);
    character_base.apply(&character_style);
    let char_delta = character_base.delta(&cp);
    let style_keys = character_style.keys();
    let character_style_overrides = char_delta.keys().iter().filter(|key| style_keys.contains(key)).count();
    // The text's own formatting over its paragraph, as Create New Style from Selection captures it.
    let mut own = character_style.clone();
    own.merge(&cf.over);
    // The selected text (its start, on one line), for previews such as the font menu's.
    let selected = selected_text_preview(story.text.get(r.start..r.end).unwrap_or_default().chars());
    // Whether the paragraph at the start of the selection, in any target, holds right-to-left
    // letters, so the interface can offer paragraph direction where it hides it otherwise. Only that
    // paragraph is read, as the paragraph controls do, so a whole selected story costs no more than a
    // caret: the panels ask for these attributes many times per repaint.
    let rtl_text = targets.iter().any(|t| {
        st.doc.text_story(t.story, t.cell).is_some_and(|story| {
            story
                .paras_touching(t.range.start..t.range.start)
                .into_iter()
                .any(|(_, pr)| story.text.get(pr).unwrap_or_default().chars().any(|c| c.is_alphabetic() && designcraft_fonts::is_rtl(c)))
        })
    });
    let mut out = json!({"story": sid.0, "paragraphStyle": pf.style, "characterStyle": cf.style, "para": pp, "chars": cp, "ownChars": own,
        "paraOverrides": style_para.delta(&pp).count() + style_chars.delta(&base).count(),
        "charOverrides": char_delta.count(), "characterStyleOverrides": character_style_overrides,
        "selectedText": selected.trim(), "rightToLeftText": rtl_text});
    let mut stories = s.doc()?.selected_story_ids();
    if stories.is_empty() {
        stories.push(sid);
    }
    out["storyOptions"] = story_options_of(&st.doc, &stories);
    if bool_or(p, "mixed", false) {
        out["paraMixed"] = json!(mixed_para_attrs(&st.doc, &targets));
        out["charsMixed"] = json!(mixed_char_attrs(&st.doc, &targets));
    }
    Ok(out)
}

/// The story options of `stories`, as story.options names them; a value that differs between
/// the stories is null.
fn story_options_of(doc: &designcraft_doc::Document, stories: &[StoryId]) -> Value {
    let mut values = stories.iter().filter_map(|sid| doc.story(*sid)).map(|st| st.optical_margin);
    let Some(first) = values.next() else { return json!({"opticalMargin": null, "opticalMarginSize": null}) };
    let (mut on, mut size) = (Some(first.on), Some(first.size));
    for om in values {
        on = on.filter(|v| *v == om.on);
        size = size.filter(|v| *v == om.size);
    }
    json!({"opticalMargin": on, "opticalMarginSize": size})
}

/// The paragraph attributes whose resolved values differ across the paragraphs of `targets`.
fn mixed_para_attrs(doc: &designcraft_doc::Document, targets: &[Target]) -> Vec<String> {
    let mut first: Option<serde_json::Map<String, Value>> = None;
    let mut mixed = std::collections::BTreeSet::new();
    for t in targets {
        let Some(story) = doc.text_story(t.story, t.cell) else { continue };
        let a = story.para_at(t.range.start);
        let b = story.para_at(t.range.end.max(t.range.start));
        for pf in story.paras.get(a..=b).unwrap_or(&[]) {
            let Ok(Value::Object(v)) = serde_json::to_value(doc.styles.resolve_para(pf).0) else { continue };
            match &first {
                None => first = Some(v),
                Some(f) => mixed.extend(v.into_iter().filter(|(k, x)| f.get(k) != Some(x)).map(|(k, _)| k)),
            }
        }
    }
    mixed.into_iter().collect()
}

/// The character attributes that differ across the selected text (resolved, as `chars` reports them for the
/// selection's start): the text of every target, run by run, with its paragraph's formatting under it. The
/// paragraph returns count only where a target holds nothing else (an empty paragraph, an empty cell).
fn mixed_char_attrs(doc: &designcraft_doc::Document, targets: &[Target]) -> Vec<String> {
    let mut first: Option<serde_json::Map<String, Value>> = None;
    let mut mixed = std::collections::BTreeSet::new();
    for t in targets {
        let Some(story) = doc.text_story(t.story, t.cell) else { continue };
        let only_returns = story.text.get(t.range.clone()).is_some_and(|x| x.chars().all(|c| c == '\n'));
        for (rr, f) in story.runs() {
            let (a, b) = (rr.start.max(t.range.start), rr.end.min(t.range.end));
            if a >= b || (!only_returns && story.text.get(a..b).is_some_and(|x| x.chars().all(|c| c == '\n'))) {
                continue;
            }
            let Some(pf) = story.paras.get(story.para_at(a)) else { continue };
            let base = doc.styles.resolve_para(pf).1;
            let Ok(Value::Object(v)) = serde_json::to_value(doc.styles.resolve_char(&base, f)) else { continue };
            match &first {
                None => first = Some(v),
                Some(x) => mixed.extend(v.into_iter().filter(|(k, y)| x.get(k) != Some(y)).map(|(k, _)| k)),
            }
        }
    }
    mixed.into_iter().collect()
}

#[cfg(test)]
mod story_options_tests {
    use super::*;

    #[test]
    fn malformed_explicit_story_targets_do_not_change_the_selection() {
        let mut s = Session::new();
        s.execute("file.new", &json!({})).unwrap();
        let r = s.execute("frame.create", &json!({"rect": [0, 0, 300, 200], "content": "text", "text": "Selected"})).unwrap();
        let sid = StoryId(r["story"].as_u64().unwrap());
        for target in ["story", "frame"] {
            for invalid in [json!("invalid"), json!(-1), json!(1.5), json!(true), json!({}), json!([]), json!(999_999)] {
                let mut params = json!({"opticalMargin": true});
                params[target] = invalid;
                assert!(s.execute("story.options", &params).is_err(), "{params}");
                assert!(!story(&s, sid).on, "{params} changed the selected story");
            }
        }
        // Selection fallback still works when neither explicit target is supplied.
        s.execute("story.options", &json!({"opticalMargin": true})).unwrap();
        assert!(story(&s, sid).on);
        s.execute("story.options", &json!({"frame": r["id"], "opticalMargin": false})).unwrap();
        assert!(!story(&s, sid).on);
    }

    #[test]
    fn story_options_treat_null_targets_as_absent_and_validate_both_explicit_ids() {
        let mut s = Session::new();
        s.execute("file.new", &json!({})).unwrap();
        let a = s.execute("frame.create", &json!({"rect": [0, 0, 300, 200], "content": "text", "text": "Explicit"})).unwrap();
        let b = s.execute("frame.create", &json!({"rect": [0, 300, 300, 500], "content": "text", "text": "Selected"})).unwrap();
        let aid = StoryId(a["story"].as_u64().unwrap());
        let bid = StoryId(b["story"].as_u64().unwrap());
        for targets in [json!({"story": null}), json!({"frame": null}), json!({"story": null, "frame": null})] {
            let mut p = targets;
            p["opticalMargin"] = json!(true);
            s.execute("story.options", &p).unwrap();
            assert!(story(&s, bid).on);
            assert!(!story(&s, aid).on);
            s.execute("edit.undo", &json!({})).unwrap();
            assert!(!story(&s, bid).on);
        }
        for targets in [json!({"story": null, "frame": a["id"]}), json!({"story": a["story"], "frame": null})] {
            let mut p = targets;
            p["opticalMargin"] = json!(true);
            s.execute("story.options", &p).unwrap();
            assert!(story(&s, aid).on);
            assert!(!story(&s, bid).on);
            s.execute("edit.undo", &json!({})).unwrap();
        }
        // Even a frame ignored by story precedence must be valid when explicitly supplied.
        let non_text = s.execute("frame.create", &json!({"rect": [400, 0, 500, 100]})).unwrap();
        for (targets, message) in [
            (json!({"frame": 999_999}), "no such frame 999999".to_string()),
            (json!({"frame": non_text["id"]}), format!("frame {} holds no text", non_text["id"])),
            (json!({"story": 999_999}), "no such story 999999".to_string()),
            (json!({"story": a["story"], "frame": 999_999}), "no such frame 999999".to_string()),
        ] {
            let mut p = targets;
            p["opticalMargin"] = json!(true);
            assert!(s.execute("story.options", &p).unwrap_err().to_string().contains(&message), "{p}: expected {message}");
            assert!(!story(&s, aid).on);
            assert!(!story(&s, bid).on);
        }
    }

    fn first_x(s: &Session, sid: StoryId) -> f64 {
        let cs = s.cache.get(&s.doc().unwrap().doc, sid, None);
        cs.frames[0].lines[0].glyphs[0].x
    }

    fn story(s: &Session, sid: StoryId) -> designcraft_doc::OpticalMargin {
        s.doc().unwrap().doc.story(sid).unwrap().optical_margin
    }

    #[test]
    fn story_options_set_optical_margin_with_one_undo_step_each() {
        let mut s = Session::new();
        s.execute("file.new", &json!({})).unwrap();
        let r = s.execute("frame.create", &json!({"rect": [0, 0, 300, 200], "content": "text", "text": "“Hung” words."})).unwrap();
        let sid = StoryId(r["story"].as_u64().unwrap());
        let flush = first_x(&s, sid);
        // The selected frame's story.
        s.execute("story.options", &json!({"opticalMargin": true})).unwrap();
        assert_eq!(story(&s, sid), designcraft_doc::OpticalMargin { on: true, size: 12.0 });
        let hung = first_x(&s, sid);
        assert!(hung < flush - 1.0, "{hung} {flush}");
        s.execute("story.options", &json!({"story": sid.0, "opticalMarginSize": 24})).unwrap();
        assert_eq!(story(&s, sid).size, 24.0);
        assert!(first_x(&s, sid) < hung - 1.0);
        s.execute("edit.undo", &json!({})).unwrap();
        assert_eq!(story(&s, sid), designcraft_doc::OpticalMargin { on: true, size: 12.0 });
        s.execute("edit.undo", &json!({})).unwrap();
        assert!(!story(&s, sid).on);
        assert_eq!(first_x(&s, sid), flush);
        // Hostile sizes.
        s.execute("story.options", &json!({"story": sid.0, "opticalMarginSize": 1e9})).unwrap();
        assert_eq!(story(&s, sid).size, designcraft_doc::OpticalMargin::MAX_SIZE);
        for bad in [json!({"opticalMarginSize": "big"}), json!({"opticalMargin": 1}), json!({}), json!({"story": 999_999, "opticalMargin": true})] {
            assert!(s.execute("story.options", &bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn ignore_optical_margin_through_type_para_and_paragraph_styles() {
        let mut s = Session::new();
        s.execute("file.new", &json!({})).unwrap();
        let r = s.execute("frame.create", &json!({"rect": [0, 0, 300, 200], "content": "text", "text": "“Hung” words."})).unwrap();
        let sid = StoryId(r["story"].as_u64().unwrap());
        let flush = first_x(&s, sid);
        s.execute("story.options", &json!({"opticalMargin": true})).unwrap();
        assert!(first_x(&s, sid) < flush - 1.0);
        let ignored = |s: &Session| s.doc().unwrap().doc.story(sid).unwrap().paras[0].para.ignore_optical_margin;
        s.execute("type.para", &json!({"attrs": {"ignoreOpticalMargin": true}})).unwrap();
        assert_eq!(ignored(&s), Some(true));
        assert_eq!(first_x(&s, sid), flush);
        s.execute("edit.undo", &json!({})).unwrap();
        assert_eq!(ignored(&s), None);
        s.execute("style.paragraph.create", &json!({"name": "Flush", "para": {"ignoreOpticalMargin": true}})).unwrap();
        let resolved = |s: &Session| s.doc().unwrap().doc.styles.resolve_para_style("Flush").0.ignore_optical_margin;
        assert!(resolved(&s));
        s.execute("style.paragraph.edit", &json!({"name": "Flush", "para": {"ignoreOpticalMargin": false}})).unwrap();
        assert!(!resolved(&s));
        s.execute("edit.undo", &json!({})).unwrap();
        assert!(resolved(&s));
        s.execute("style.paragraph.apply", &json!({"name": "Flush"})).unwrap();
        assert_eq!(first_x(&s, sid), flush);
    }

    #[test]
    fn selection_attrs_report_the_story_options_with_differences_as_null() {
        let mut s = Session::new();
        s.execute("file.new", &json!({})).unwrap();
        let a = s.execute("frame.create", &json!({"rect": [0, 0, 300, 200], "content": "text", "text": "One"})).unwrap();
        let b = s.execute("frame.create", &json!({"rect": [0, 300, 300, 500], "content": "text", "text": "Two"})).unwrap();
        let options = |s: &mut Session| s.execute("type.selectionAttrs", &json!({})).unwrap()["storyOptions"].clone();
        assert_eq!(options(&mut s), json!({"opticalMargin": false, "opticalMarginSize": 12.0}));
        s.execute("story.options", &json!({"story": b["story"], "opticalMargin": true, "opticalMarginSize": 18})).unwrap();
        assert_eq!(options(&mut s), json!({"opticalMargin": true, "opticalMarginSize": 18.0}), "the selected frame's story");
        s.execute("selection.set", &json!({"ids": [a["id"], b["id"]]})).unwrap();
        assert_eq!(options(&mut s), json!({"opticalMargin": null, "opticalMarginSize": null}));
        s.execute("story.options", &json!({"opticalMarginSize": 18})).unwrap();
        assert_eq!(options(&mut s), json!({"opticalMargin": null, "opticalMarginSize": 18.0}));
    }

    #[test]
    fn selection_attrs_report_right_to_left_text_in_any_selected_frame() {
        let mut s = Session::new();
        s.execute("file.new", &json!({})).unwrap();
        let a = s.execute("frame.create", &json!({"rect": [0, 0, 300, 200], "content": "text", "text": "Latin"})).unwrap();
        let b = s.execute("frame.create", &json!({"rect": [0, 300, 300, 500], "content": "text", "text": "שלום"})).unwrap();
        let mark = s.execute("frame.create", &json!({"rect": [0, 600, 300, 700], "content": "text", "text": "Latin\u{200f}"})).unwrap();
        let rtl = |s: &mut Session| s.execute("type.selectionAttrs", &json!({})).unwrap()["rightToLeftText"].clone();
        s.execute("selection.set", &json!({"ids": [a["id"], mark["id"]]})).unwrap();
        assert_eq!(rtl(&mut s), false, "a Right-to-Left Mark is no right-to-left letter");
        s.execute("selection.set", &json!({"ids": [a["id"], b["id"]]})).unwrap();
        assert_eq!(rtl(&mut s), true, "the Hebrew frame counts though the Latin one comes first");
    }
}

#[cfg(test)]
mod story_direction_tests {
    use designcraft_doc::{ItemId, StoryId};
    use serde_json::json;

    use crate::Session;

    fn frame(s: &mut Session, rect: [f64; 4], text: &str, vertical: bool) -> (ItemId, StoryId) {
        let r = s.execute("frame.create", &json!({"rect": rect, "content": "text", "text": text, "caret": false, "vertical": vertical})).unwrap();
        (ItemId(r["id"].as_u64().unwrap()), StoryId(r["story"].as_u64().unwrap()))
    }

    /// Which frames of the story are composed vertically, in thread order.
    fn composed(s: &Session, sid: StoryId) -> Vec<bool> {
        s.cache.get(&s.doc().unwrap().doc, sid, None).frames.iter().map(|f| f.vertical).collect()
    }

    #[test]
    fn story_direction_turns_every_frame_of_the_story() {
        let mut s = Session::new();
        s.execute("file.new", &json!({})).unwrap();
        let (a, sid) = frame(&mut s, [72.0, 72.0, 200.0, 400.0], "縦書きの文章です。", false);
        let (b, _) = frame(&mut s, [300.0, 72.0, 428.0, 400.0], "", false);
        s.edit(|d, _| Ok(d.thread(a, b)?)).unwrap();
        assert_eq!(composed(&s, sid), [false, false]);
        // From the second frame selected, through Type ▸ Story Direction.
        s.execute("selection.set", &json!({"ids": [b.0]})).unwrap();
        s.execute("type.storyDirection", &json!({"vertical": true})).unwrap();
        assert_eq!(composed(&s, sid), [true, true]);
        // From a caret in the text.
        s.execute("text.select", &json!({"story": sid.0, "anchor": 0, "focus": 0})).unwrap();
        s.execute("type.storyDirection", &json!({"vertical": false})).unwrap();
        assert_eq!(composed(&s, sid), [false, false]);
        // The frame option sets the frame's story.
        s.execute("object.textFrameOptions", &json!({"ids": [a.0], "vertical": true})).unwrap();
        assert_eq!(composed(&s, sid), [true, true]);
        // Undo puts it back.
        s.execute("edit.undo", &json!({})).unwrap();
        assert_eq!(composed(&s, sid), [false, false]);
    }

    #[test]
    fn a_frame_threaded_onto_a_vertical_story_turns_vertical() {
        let mut s = Session::new();
        s.execute("file.new", &json!({})).unwrap();
        let (a, sid) = frame(&mut s, [72.0, 72.0, 200.0, 400.0], "縦書きの文章です。", true);
        let (b, _) = frame(&mut s, [300.0, 72.0, 428.0, 400.0], "", false);
        let c = s.execute("frame.create", &json!({"rect": [450, 72, 550, 400]})).unwrap();
        let c = ItemId(c["id"].as_u64().unwrap());
        s.edit(|d, _| {
            d.thread(a, b)?;
            Ok(d.thread(b, c)?)
        })
        .unwrap();
        assert_eq!(composed(&s, sid), [true, true, true]);
    }
}

#[cfg(test)]
mod story_query_contract_tests {
    use serde_json::json;
    #[test]
    fn missing_story_errors_but_valid_empty_and_selected_stories_succeed() {
        let mut s = crate::Session::new();
        s.execute("file.new", &json!({})).unwrap();
        assert!(s.execute("story.get", &json!({"story":999})).unwrap_err().to_string().contains("no such story"));
        let f = s.execute("frame.create", &json!({"rect":[36,36,300,200],"content":"text"})).unwrap();
        assert_eq!(s.execute("story.get", &json!({"story":f["story"]})).unwrap()["text"], "");
        assert_eq!(s.execute("story.get", &json!({"frame":f["id"]})).unwrap()["text"], "");
        s.execute("text.select", &json!({"story":f["story"],"anchor":0})).unwrap();
        assert_eq!(s.execute("story.get", &json!({})).unwrap()["text"], "");
    }

    #[test]
    fn kenten_shatai_auto_tcy_and_grid_settings_take_checked_values() {
        use designcraft_doc::cjk::CharacterAlignment;
        use designcraft_doc::cjk_settings::{KentenKind, KentenPosition};
        let mut s = crate::Session::new();
        s.execute("file.new", &json!({})).unwrap();
        let r = s.execute("frame.create", &json!({"rect": [72, 72, 200, 400], "content": "text", "text": "縦書き12年", "vertical": true})).unwrap();
        let sid = designcraft_doc::StoryId(r["story"].as_u64().unwrap());
        s.execute("text.select", &json!({"story": sid.0, "anchor": 0, "focus": "縦書き".len()})).unwrap();
        let chars = |s: &crate::Session| s.doc().unwrap().doc.stories[&sid].char_format_at(1).over.clone();
        let para = |s: &crate::Session| s.doc().unwrap().doc.stories[&sid].paras[0].para.clone();
        // Any setting turns kenten on; values are clamped and text is capped.
        let long = "★".repeat(10_000);
        s.execute(
            "type.kenten",
            &json!({"kind": "custom", "character": long, "size": 1e300, "distance": -1e300, "xScale": 0, "fillTint": 250, "position": "belowLeft"}),
        )
        .unwrap();
        let a = chars(&s);
        assert_eq!((a.kenten, a.kenten_kind, a.kenten_position), (Some(true), Some(KentenKind::Custom), Some(KentenPosition::BelowLeft)));
        assert_eq!(a.kenten_character.as_ref().map(|c| c.chars().count()), Some(designcraft_doc::cjk_settings::KENTEN_MARK_MAX_CHARS));
        assert_eq!(
            (a.kenten_size, a.kenten_distance, a.kenten_x_scale, a.kenten_fill_tint),
            (Some(Some(1296.0)), Some(-1296.0), Some(0.01), Some(Some(1.0)))
        );
        // Bad values change nothing.
        for bad in [json!({"kind": "sparkle"}), json!({"size": "big"}), json!({"character": 5}), json!({"on": "yes"}), json!({"overprintFill": 1})] {
            assert!(s.execute("type.kenten", &bad).is_err(), "{bad}");
        }
        assert_eq!(chars(&s), a);
        s.execute("type.kenten", &json!({"on": false})).unwrap();
        assert_eq!((chars(&s).kenten, chars(&s).kenten_kind), (Some(false), Some(KentenKind::Custom)), "off keeps the settings");
        // Shatai.
        s.execute("type.shatai", &json!({"magnification": 1e9, "angle": -30, "adjustRotation": true})).unwrap();
        let a = chars(&s);
        assert_eq!((a.shatai_magnification, a.shatai_angle, a.shatai_adjust_rotation), (Some(90.0), Some(150.0), Some(true)));
        assert!(s.execute("type.shatai", &json!({})).is_err());
        assert!(s.execute("type.shatai", &json!({"angle": [45]})).is_err());
        // Paragraph settings.
        s.execute("type.autoTateChuYoko", &json!({"digits": 1e12, "includeRoman": true})).unwrap();
        assert_eq!((para(&s).auto_tcy, para(&s).auto_tcy_include_roman), (Some(designcraft_compose::shape::AUTO_TCY_MAX), Some(true)));
        s.execute("type.gridSettings", &json!({"alignment": "emCenter", "firstLineOnly": true, "gyoudori": 1e12, "paragraphGyoudori": true}))
            .unwrap();
        let p = para(&s);
        assert_eq!((p.grid_align, p.grid_reference), (Some(designcraft_doc::GridAlign::FirstLineOnly), Some(CharacterAlignment::EmCenter)));
        assert_eq!((p.grid_gyoudori, p.paragraph_gyoudori), (Some(100), Some(true)));
        assert!(s.execute("type.gridSettings", &json!({"alignment": "middle"})).is_err());
        s.execute("type.gridSettings", &json!({"alignment": "none"})).unwrap();
        assert_eq!(para(&s).grid_align, Some(designcraft_doc::GridAlign::None));
        s.execute("type.rotateRoman", &json!({})).unwrap();
        assert_eq!(para(&s).rotate_roman, Some(true));
        s.execute("type.rotateRoman", &json!({})).unwrap();
        assert_eq!(para(&s).rotate_roman, Some(false));
        s.execute("type.romanWordBreak", &json!({"on": true})).unwrap();
        assert_eq!(para(&s).roman_word_break, Some(true));
        // The story still composes with every setting at its limit.
        let cs = designcraft_compose::compose_story(&s.doc().unwrap().doc, sid, &Default::default());
        assert!(!cs.frames.is_empty());
    }
}

#[cfg(test)]
mod selection_mixed_tests {
    use super::*;

    fn attrs(s: &mut Session, sid: u64, anchor: usize, focus: usize) -> Value {
        s.execute("text.select", &json!({"story": sid, "anchor": anchor, "focus": focus})).unwrap();
        s.execute("type.selectionAttrs", &json!({"mixed": true})).unwrap()
    }

    #[test]
    fn chars_mixed_names_the_character_attributes_that_differ() {
        let mut s = Session::new();
        s.execute("file.new", &json!({})).unwrap();
        let r = s.execute("frame.create", &json!({"rect": [0, 0, 300, 200], "content": "text", "text": "Large small"})).unwrap();
        let sid = r["story"].as_u64().unwrap();
        s.execute("text.select", &json!({"story": sid, "anchor": 0, "focus": 5})).unwrap();
        s.execute("type.char", &json!({"attrs": {"size": 20, "tracking": 25}})).unwrap();
        // The whole text: size and tracking differ, `chars` still reports the first character.
        let all = attrs(&mut s, sid, 0, 11);
        let mixed: Vec<String> = serde_json::from_value(all["charsMixed"].clone()).unwrap();
        assert!(mixed.contains(&"size".to_string()) && mixed.contains(&"tracking".to_string()), "{mixed:?}");
        assert_eq!(all["chars"]["size"], 20.0);
        // One run alone is uniform.
        assert_eq!(attrs(&mut s, sid, 0, 5)["charsMixed"], json!([]));
        assert_eq!(attrs(&mut s, sid, 6, 11)["charsMixed"], json!([]));
        // Without `mixed`, nothing extra is reported.
        s.execute("text.select", &json!({"story": sid, "anchor": 0, "focus": 11})).unwrap();
        assert!(s.execute("type.selectionAttrs", &json!({})).unwrap().get("charsMixed").is_none());
    }

    #[test]
    fn story_get_reports_lines_wider_than_their_column() {
        let mut s = Session::new();
        s.execute("file.new", &json!({})).unwrap();
        let r =
            s.execute("frame.create", &json!({"rect": [100, 100, 260, 160], "content": "text", "text": "Sistemas de control de acceso"})).unwrap();
        let sid = r["story"].as_u64().unwrap();
        s.execute("text.select", &json!({"story": sid, "anchor": 0, "focus": 29})).unwrap();
        s.execute("type.char", &json!({"attrs": {"size": 20}})).unwrap();
        let story = |s: &mut Session| s.execute("story.get", &json!({"story": sid})).unwrap();
        assert_eq!(story(&mut s)["tooWide"], json!([]), "the title breaks into lines that fit");
        // No Break: one line, wider than the 160 pt frame
        s.execute("text.select", &json!({"story": sid, "anchor": 0, "focus": 29})).unwrap();
        s.execute("type.char", &json!({"attrs": {"noBreak": true}})).unwrap();
        let got = story(&mut s);
        assert_eq!(got["lines"], 1);
        assert_eq!(got["tooWide"], json!([[0, 29]]));
    }

    #[test]
    fn story_get_reports_words_split_because_they_are_wider_than_their_column() {
        let mut s = Session::new();
        s.execute("file.new", &json!({})).unwrap();
        // "NOWY" at 20 pt is wider than the 30 pt frame: it is set on several lines, split between letters.
        let r = s.execute("frame.create", &json!({"rect": [100, 100, 130, 300], "content": "text", "text": "a NOWY b"})).unwrap();
        let sid = r["story"].as_u64().unwrap();
        s.execute("text.select", &json!({"story": sid, "anchor": 0, "focus": 8})).unwrap();
        s.execute("type.char", &json!({"attrs": {"size": 20}})).unwrap();
        s.execute("type.para", &json!({"attrs": {"hyphenate": false}})).unwrap();
        let got = s.execute("story.get", &json!({"story": sid})).unwrap();
        assert_eq!(got["splitWords"], json!([[2, 6]]), "{got}");
        // Wide enough for the word: nothing is split.
        let id = r["id"].as_u64().unwrap();
        s.execute("transform.resize", &json!({"from": [100, 100, 130, 300], "to": [100, 100, 300, 300], "ids": [id]})).unwrap();
        assert_eq!(s.execute("story.get", &json!({"story": sid})).unwrap()["splitWords"], json!([]));
    }

    #[test]
    fn story_get_reports_the_room_a_break_leaves_in_its_column() {
        let mut s = Session::new();
        s.execute("file.new", &json!({})).unwrap();
        // One line, then a column break: the rest of the 200 pt column stays empty.
        let r = s.execute("frame.create", &json!({"rect": [100, 100, 300, 300], "content": "text", "text": "one\u{E002}\ntwo"})).unwrap();
        let sid = r["story"].as_u64().unwrap();
        let got = s.execute("story.get", &json!({"story": sid})).unwrap();
        let col = &got["columns"][0];
        assert_eq!(col["break"], json!({"at": 3, "kind": "column"}), "{got}");
        assert!(col["free"].as_f64().unwrap() > 170.0 && col["free"].as_f64().unwrap() < 200.0, "{got}");
        // Without the break both lines stand in the column and nothing ends it early.
        s.execute("story.replaceRange", &json!({"story": sid, "start": 3, "end": 6, "text": ""})).unwrap();
        let got = s.execute("story.get", &json!({"story": sid})).unwrap();
        assert_eq!(got["columns"][0]["break"], json!(null), "{got}");
        assert_eq!(got["columns"].as_array().unwrap().len(), 1, "{got}");
    }

    #[test]
    fn story_get_reports_a_break_in_its_own_paragraph_after_a_table() {
        let mut s = Session::new();
        s.execute("file.new", &json!({})).unwrap();
        // A table in a paragraph of its own, then a paragraph that is only a column break.
        let r = s.execute("frame.create", &json!({"rect": [100, 100, 300, 400], "content": "text", "text": "\n\u{E002}\ntwo"})).unwrap();
        let sid = r["story"].as_u64().unwrap();
        s.execute("text.select", &json!({"story": sid, "anchor": 0, "focus": 0})).unwrap();
        s.execute("table.insert", &json!({"rows": 1, "cols": 1})).unwrap();
        let got = s.execute("story.get", &json!({"story": sid})).unwrap();
        let text = got["text"].as_str().unwrap();
        let at = text.find('\u{E002}').unwrap();
        assert!(text[..at].ends_with("\u{E009}\n"), "{text:?}");
        assert_eq!(got["columns"][0]["break"], json!({"at": at, "kind": "column"}), "{got}");
    }

    #[test]
    fn inspect_reports_the_undo_depth() {
        let mut s = Session::new();
        s.execute("file.new", &json!({})).unwrap();
        let r = s.execute("frame.create", &json!({"rect": [0, 0, 300, 200], "content": "text", "text": "Text"})).unwrap();
        let sid = r["story"].as_u64().unwrap();
        let depth = |s: &mut Session| s.execute("document.inspect", &json!({})).unwrap()["undoDepth"].as_u64().unwrap();
        let before = depth(&mut s);
        s.execute("text.select", &json!({"story": sid, "anchor": 0, "focus": 4})).unwrap();
        assert_eq!(depth(&mut s), before, "a selection is no undo step");
        s.execute("type.char", &json!({"attrs": {"size": 20}})).unwrap();
        assert_eq!(depth(&mut s), before + 1);
        s.execute("edit.undo", &json!({})).unwrap();
        assert_eq!(depth(&mut s), before);
    }

    #[test]
    fn undo_position_keeps_counting_past_the_history_limit() {
        let mut s = Session::new();
        s.execute("file.new", &json!({})).unwrap();
        let r = s.execute("frame.create", &json!({"rect": [0, 0, 300, 200], "content": "text", "text": "Text"})).unwrap();
        let sid = r["story"].as_u64().unwrap();
        s.doc_mut().unwrap().history.limit = 3;
        let inspect = |s: &mut Session| s.execute("document.inspect", &json!({})).unwrap();
        s.execute("text.select", &json!({"story": sid, "anchor": 0, "focus": 4})).unwrap();
        for size in [10, 11, 12] {
            s.execute("type.char", &json!({"attrs": {"size": size}})).unwrap();
        }
        let mark = inspect(&mut s)["undoPosition"].as_u64().unwrap();
        for size in [13, 14] {
            s.execute("type.char", &json!({"attrs": {"size": size}})).unwrap();
        }
        let now = inspect(&mut s);
        assert_eq!(now["undoDepth"], 3, "the history is full");
        assert_eq!(now["undoPosition"].as_u64().unwrap(), mark + 2, "but the position still counts");
        for _ in 0..2 {
            s.execute("edit.undo", &json!({})).unwrap();
        }
        assert_eq!(inspect(&mut s)["undoPosition"].as_u64().unwrap(), mark);
        s.execute("text.select", &json!({"story": sid, "anchor": 0, "focus": 4})).unwrap();
        assert_eq!(s.execute("type.selectionAttrs", &json!({})).unwrap()["chars"]["size"], 12.0);
        s.execute("edit.redo", &json!({})).unwrap();
        assert_eq!(inspect(&mut s)["undoPosition"].as_u64().unwrap(), mark + 1);
        // edit.history: the same numbers without the rest of the document
        let h = s.execute("edit.history", &json!({})).unwrap();
        assert_eq!(h["undoPosition"].as_u64().unwrap(), mark + 1);
        assert_eq!(h["undoDepth"], inspect(&mut s)["undoDepth"]);
        assert_eq!(h["redoDepth"], 1);
    }
}
