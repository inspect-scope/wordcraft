//! Admission checks for rebuilding a TOC in a disposable PDF session.

use super::{
    CmdError, CmdResult, FieldCode, InlineObject, OBJ, Paragraph, Pos, Session, StoryRef, Value, json, level_range, toc_entries, toc_range,
    update_toc,
};

const MAX_INSTRUCTION_BYTES: usize = 4096;
const MAX_ENTRIES: usize = 10_000;
const MAX_CACHED_BOOKMARKS: usize = 10_000;
const MAX_BOOKMARK_TEXT_BYTES: usize = 4 * 1024 * 1024;

fn failed(reason: &str) -> CmdError {
    CmdError::Failed(format!("PDF TOC refresh: {reason}"))
}

fn is_toc(instr: &str) -> bool {
    instr.split_whitespace().next().is_some_and(|name| name.eq_ignore_ascii_case("TOC"))
}

fn valid_levels(text: &str) -> bool {
    let mut parts = text.split('-');
    let level = |s: &str| s.trim().parse::<u8>().ok().filter(|n| (1..=9).contains(n));
    let Some(a) = parts.next().and_then(level) else { return false };
    let b = match parts.next() {
        Some(s) => match level(s) {
            Some(b) => b,
            None => return false,
        },
        None => a,
    };
    parts.next().is_none() && a <= b
}

fn check_switches(code: &FieldCode) -> Result<(), CmdError> {
    let mut seen = std::collections::HashSet::new();
    for (key, arg) in &code.switches {
        if !seen.insert(*key) {
            return Err(failed("repeated TOC switches are unsupported"));
        }
        let valid = match key {
            'h' | 'u' | 'z' => arg.is_none(),
            'o' => arg.as_deref().is_none_or(valid_levels),
            'l' => arg.as_deref().is_some_and(valid_levels),
            'n' => arg.as_deref().is_none_or(valid_levels),
            'p' => arg.is_some(),
            'f' => true,
            't' => arg.as_deref().is_some_and(|text| {
                let text = text.trim_end_matches(|c: char| matches!(c, ',' | ';') || c.is_whitespace());
                let parts: Vec<_> = text.split([',', ';']).collect();
                !parts.is_empty()
                    && parts.len() % 2 == 0
                    && parts.chunks(2).all(|pair| {
                        pair.first().is_some_and(|s| !s.trim().is_empty()) && pair.get(1).is_some_and(|s| !s.contains('-') && valid_levels(s))
                    })
            }),
            _ => false,
        };
        if !valid {
            return Err(failed("unsupported or malformed TOC switch"));
        }
    }
    if !code.args.is_empty() || (code.has('l') && !code.has('f')) || !['o', 'u', 't', 'f'].iter().any(|key| code.has(*key)) {
        return Err(failed("TOC needs supported heading, style or TC selectors"));
    }
    Ok(())
}

struct Table {
    start: usize,
    code: FieldCode,
    split_end: Option<Pos>,
    marks: Vec<EntryMark>,
}

struct EntryMark {
    entry: usize,
    off: usize,
    name: String,
}

fn cached_marks(
    s: &Session,
    at: &Pos,
    end: Option<&Pos>,
    last: usize,
    entries: &[super::toc::TocEntry],
    code: &FieldCode,
) -> Result<Vec<EntryMark>, CmdError> {
    let mut names = std::collections::HashMap::<String, (usize, usize)>::new();
    for story in std::iter::once(StoryRef::Body).chain(s.doc.parts.keys().copied().map(StoryRef::Part)) {
        for path in s.doc.para_paths(story) {
            let Some(para) = s.doc.para(story, &path) else { continue };
            for object in &para.objects {
                match object {
                    InlineObject::BookmarkStart { name } => names.entry(name.clone()).or_default().0 += 1,
                    InlineObject::BookmarkEnd { name } => names.entry(name.clone()).or_default().1 += 1,
                    _ => {}
                }
            }
        }
    }
    let targets = s.doc.bookmarks();
    let mut marks = Vec::new();
    let mut text_bytes = 0usize;
    for i in at.path.last()..=last {
        let para = s.doc.body.get(i).and_then(|block| block.as_para()).ok_or_else(|| failed("TOC entry is missing"))?;
        let inside = |off: usize| (i != at.path.last() || off > at.off) && end.is_none_or(|end| i != end.path.last() || off < end.off);
        if !para
            .objects_with_offsets()
            .any(|(off, object)| inside(off) && matches!(object, InlineObject::BookmarkStart { .. } | InlineObject::BookmarkEnd { .. }))
        {
            continue;
        }
        text_bytes = para
            .objects
            .iter()
            .try_fold(para.text.len(), |bytes, object| bytes.checked_add(object.plain_text().len()))
            .and_then(|bytes| text_bytes.checked_add(bytes))
            .filter(|bytes| *bytes <= MAX_BOOKMARK_TEXT_BYTES)
            .ok_or_else(|| failed("TOC bookmark text exceeds supported limits"))?;
        let mut text = String::new();
        let mut objects = para.objects.iter();
        let mut positions = Vec::new();
        for (off, ch) in para.text.char_indices() {
            if ch != OBJ {
                text.push(ch);
                continue;
            }
            let Some(object) = objects.next() else { return Err(failed("TOC object is missing")) };
            if inside(off) {
                positions.push((off, text.len(), object));
            }
            text.push_str(object.plain_text());
        }
        let mut pages = positions.iter().filter_map(|(off, plain, object)| {
            let InlineObject::Field { instr, .. } = object else { return None };
            let field = FieldCode::parse(instr);
            if field.name != "PAGEREF" || field.args.len() != 1 {
                return None;
            }
            Some((*off, *plain, field.args.into_iter().next()?))
        });
        let Some((page_off, page_plain, target)) = pages.next() else { return Err(failed("TOC bookmark target is missing")) };
        if pages.next().is_some() || names.get(&target) != Some(&(1, 1)) {
            return Err(failed("TOC bookmark target is ambiguous"));
        }
        let Some((_, target)) = targets.iter().find(|(name, _)| name == &target) else { return Err(failed("TOC bookmark target is missing")) };
        let mut matching = entries.iter().enumerate().filter(|(_, entry)| entry.path == target.path);
        let Some((index, entry)) = matching.next() else { return Err(failed("TOC bookmark heading is missing")) };
        let expected = format!("{}{}", entry.text, code.arg('p').unwrap_or("\t"));
        if matching.next().is_some() || text.get(..page_plain) != Some(expected.as_str()) {
            return Err(failed("TOC bookmark label cannot be mapped"));
        }
        let mut j = 0;
        while let Some((off, plain, object)) = positions.get(j) {
            match object {
                InlineObject::BookmarkStart { name } => {
                    if *off > page_off
                        || name.is_empty()
                        || names.get(name) != Some(&(1, 1))
                        || !matches!(positions.get(j + 1), Some((end_off, _, InlineObject::BookmarkEnd { name: other })) if off.checked_add(OBJ.len_utf8()) == Some(*end_off) && name == other)
                    {
                        return Err(failed("TOC bookmark range cannot be mapped"));
                    }
                    if marks.len() == MAX_CACHED_BOOKMARKS {
                        return Err(failed("too many TOC bookmarks"));
                    }
                    marks.push(EntryMark { entry: index, off: *plain, name: name.clone() });
                    j += 2;
                }
                InlineObject::BookmarkEnd { .. } => return Err(failed("TOC bookmark range cannot be mapped")),
                _ => j += 1,
            }
        }
    }
    marks.sort_by_key(|mark| (mark.entry, mark.off));
    Ok(marks)
}

fn restore_marks(s: &mut Session, start: usize, marks: &[EntryMark]) -> Result<(), CmdError> {
    for mark in marks.iter().rev() {
        let para = s.doc.para_mut(StoryRef::Body, &wordcraft_doc::Path::top(start + 1 + mark.entry))?;
        let props = para.props_at(mark.off).clone();
        para.insert_object(mark.off, InlineObject::BookmarkEnd { name: mark.name.clone() }, &props)?;
        para.insert_object(mark.off, InlineObject::BookmarkStart { name: mark.name.clone() }, &props)?;
    }
    Ok(())
}

fn supported_tail(para: &Paragraph, end: &Pos) -> bool {
    if end.off != 0 || para.props.style.as_deref().is_some_and(|style| style.starts_with("TOC")) {
        return false;
    }
    if para.text == format!("{OBJ}\u{000c}") && matches!(para.objects.as_slice(), [InlineObject::FieldEnd]) {
        return true;
    }
    para.text == OBJ.to_string().repeat(3)
        && matches!(para.objects.as_slice(), [InlineObject::FieldEnd, InlineObject::BookmarkStart { name }, InlineObject::BookmarkEnd { name: other }] if !name.is_empty() && name == other)
}

/// Content after a field end that starts its own paragraph is outside the field, so Word's
/// Update Table keeps it, style and all. Templates use this for a hand-made last entry.
fn kept_tail(para: &Paragraph, end: &Pos) -> bool {
    end.off == 0 && para.section.is_none()
}

fn toc_break_tail(para: &Paragraph, tail: &str) -> bool {
    para.section.is_none() && tail == "\u{000c}" && para.props.style.as_deref().is_some_and(|style| style.starts_with("TOC") && style != "TOCHeading")
}

fn internal_link_cache(object: &InlineObject) -> bool {
    let InlineObject::Field { instr, locked: false, code: false, form, .. } = object else { return false };
    if instr.len() > MAX_INSTRUCTION_BYTES || !form.is_empty() {
        return false;
    }
    let code = FieldCode::parse(instr);
    code.name == "HYPERLINK" && code.args.is_empty() && matches!(code.switches.as_slice(), [('l', Some(target))] if !target.trim().is_empty())
}

#[derive(serde::Serialize)]
enum RefreshState {
    Refreshed,
    #[serde(rename = "NoTOC")]
    NoToc,
    LockedPreserved,
}

enum Admission {
    Refresh(Table),
    Keep(RefreshState),
}

fn report(state: RefreshState) -> Value {
    json!({"tocRefresh": state})
}

/// Inspect every TOC before touching the first one. The generator only updates one body TOC.
fn admit(s: &Session) -> Result<Admission, CmdError> {
    if s.doc.settings.protection.is_some() {
        return Ok(Admission::Keep(RefreshState::LockedPreserved));
    }
    let mut found = None;
    for story in std::iter::once(StoryRef::Body).chain(s.doc.parts.keys().copied().map(StoryRef::Part)) {
        for path in s.doc.para_paths(story) {
            let Some(para) = s.doc.para(story, &path) else { continue };
            for (off, object) in para.object_offsets().into_iter().zip(&para.objects) {
                let (instr, locked) = match object {
                    InlineObject::Field { instr, locked, .. } | InlineObject::FieldStart { instr, locked, .. } if is_toc(instr) => (instr, *locked),
                    _ => continue,
                };
                if instr.len() > MAX_INSTRUCTION_BYTES {
                    return Err(failed("TOC instruction exceeds supported limits"));
                }
                // Figure lists have their own updater and stay unchanged in this mode.
                if FieldCode::parse(instr).has('c') {
                    continue;
                }
                if found.is_some() {
                    return Err(failed("multiple TOCs are unsupported"));
                }
                found = Some((Pos::new(story, path.clone(), off), instr.clone(), locked, object));
            }
        }
    }
    let Some((at, instr, locked, object)) = found else { return Ok(Admission::Keep(RefreshState::NoToc)) };
    let ranges = s.doc.field_ranges(at.story);
    if locked || ranges.iter().any(|range| range.locked && range.start < at && at < range.end) {
        return Ok(Admission::Keep(RefreshState::LockedPreserved));
    }
    let controls = s.doc.control_ranges(at.story);
    if controls.iter().any(|range| !range.control.lock.can_edit() && range.start < at && at < range.end) {
        return Ok(Admission::Keep(RefreshState::LockedPreserved));
    }
    if at.story != StoryRef::Body || at.path.depth() != 0 || ranges.iter().any(|range| range.start < at && at < range.end) {
        return Err(failed("only a top-level body TOC is supported"));
    }
    if instr.len() > MAX_INSTRUCTION_BYTES || s.doc.has_unbalanced_field_ranges() {
        return Err(failed("TOC instruction or field boundaries exceed supported limits"));
    }
    if matches!(object, InlineObject::Field { code: true, .. }) {
        return Err(failed("TOC field-code display is unsupported"));
    }
    let code = FieldCode::parse(&instr);
    check_switches(&code)?;
    let end = if matches!(object, InlineObject::FieldStart { .. }) {
        let range = ranges.iter().find(|range| range.start == at).ok_or_else(|| failed("TOC field end is missing"))?;
        if range.depth != 0 || range.end.path.depth() != 0 {
            return Err(failed("nested TOC boundaries are unsupported"));
        }
        Some(range.end.clone())
    } else {
        None
    };
    let last = end.as_ref().map_or_else(|| toc_range(s).map_or(at.path.last(), |(_, end)| end), |end| end.path.last());
    let mut split_end = None;
    if let Some(end) = &end {
        let para = s.doc.para_at(end).ok_or_else(|| failed("TOC end paragraph is missing"))?;
        let after = end.off.checked_add(OBJ.len_utf8()).ok_or_else(|| failed("TOC field offset overflow"))?;
        let tail = para.text.get(after..).ok_or_else(|| failed("TOC field end is invalid"))?;
        if !tail.is_empty() && !supported_tail(para, end) && !toc_break_tail(para, tail) && !kept_tail(para, end) {
            return Err(failed("text after the TOC field end is unsupported"));
        }
        if !tail.is_empty() || para.section.is_some() {
            split_end = Some(end.clone());
        }
        if s.doc
            .body
            .get(last + 1)
            .and_then(|block| block.as_para())
            .is_some_and(|para| para.props.style.as_deref().is_some_and(|style| style.starts_with("TOC") && style != "TOCHeading"))
        {
            return Err(failed("TOC-styled content outside the field is ambiguous"));
        }
    } else if s.doc.para_at(&at).is_none_or(|para| para.props.style.as_deref() != Some("TOCHeading"))
        || !matches!(object, InlineObject::Field { result, form, .. } if result.is_empty() && form.is_empty())
    {
        return Err(failed("inline TOC cache ownership is ambiguous"));
    }
    for i in at.path.last()..=last {
        let para = s.doc.body.get(i).and_then(|block| block.as_para()).ok_or_else(|| failed("tables inside a TOC are unsupported"))?;
        if para.section.is_some() && end.as_ref().is_none_or(|end| i != end.path.last() || end.off != 0) {
            return Err(failed("section breaks inside TOC content are unsupported"));
        }
        if para.section.is_some() && para.props.style.as_deref().is_some_and(|style| style.starts_with("TOC")) {
            return Err(failed("TOC-styled section marks are unsupported"));
        }
        for (off, object) in para.object_offsets().into_iter().zip(&para.objects) {
            if i == at.path.last() && off == at.off {
                continue;
            }
            if end.as_ref().is_some_and(|end| i == end.path.last() && off == end.off && matches!(object, InlineObject::FieldEnd)) {
                continue;
            }
            if end.as_ref().is_some_and(|end| i == end.path.last() && off > end.off) {
                continue;
            }
            match object {
                InlineObject::Field { locked: true, .. } | InlineObject::FieldStart { locked: true, .. } => {
                    return Ok(Admission::Keep(RefreshState::LockedPreserved));
                }
                InlineObject::Field { instr, .. } if FieldCode::parse(instr).name == "PAGEREF" => {}
                object if internal_link_cache(object) => {}
                InlineObject::BookmarkStart { .. } | InlineObject::BookmarkEnd { .. } if i != at.path.last() || off > at.off => {}
                _ => return Err(failed("TOC contains unsupported objects or field nesting")),
            }
        }
    }
    let entries = toc_entries(s, &code);
    if entries.len() > MAX_ENTRIES {
        return Err(failed("too many TOC entries"));
    }
    let marks = cached_marks(s, &at, end.as_ref(), last, &entries, &code)?;
    for entry in entries {
        let Some(para) = s.doc.para(StoryRef::Body, &entry.path) else { continue };
        let target = Pos::new(StoryRef::Body, entry.path.clone(), entry.lead);
        if controls.iter().any(|range| !range.control.lock.can_edit() && range.start < target && target < range.end) {
            return Ok(Admission::Keep(RefreshState::LockedPreserved));
        }
        if para.runs.iter().any(|run| {
            let props = s.doc.styles.resolve_char(para.props.style.as_deref(), &run.props);
            props.hidden || props.del.is_some()
        }) {
            return Err(failed("hidden or deleted TOC headings are unsupported"));
        }
    }
    let moves_to_previous = end.is_some()
        && at.off == 0
        && at
            .path
            .last()
            .checked_sub(1)
            .and_then(|i| s.doc.body.get(i))
            .and_then(|block| block.as_para())
            .is_some_and(|para| para.props.style.as_deref() == Some("TOCHeading") || para.is_empty() && para.objects.is_empty());
    let start = at.path.last().saturating_sub(usize::from(moves_to_previous));
    if moves_to_previous && s.doc.body.get(start).and_then(|block| block.as_para()).is_some_and(|para| para.section.is_some()) {
        return Err(failed("TOC heading ends a different section"));
    }
    Ok(Admission::Refresh(Table { start, code, split_end, marks }))
}

fn unwrap_gallery(s: &Session) -> Result<Option<Session>, CmdError> {
    use wordcraft_doc::control::{ControlKind, ControlLock};
    if s.doc.settings.protection.is_some() {
        return Ok(None);
    }
    let fields = s.doc.field_ranges(StoryRef::Body);
    let controls = s.doc.control_ranges(StoryRef::Body);
    let Some(control) = controls.iter().find(|control| {
        control.depth == 0
            && control.control.lock == ControlLock::Unlocked
            && matches!(&control.control.kind, ControlKind::Gallery { list: false, gallery, .. } if gallery == "Table of Contents")
            && fields.iter().any(|field| {
                is_toc(&field.instr)
                    && !FieldCode::parse(&field.instr).is_table_of_figures()
                    && field.depth == 0
                    && field.start.path.depth() == 0
                    && control.contains(&field.start)
                    && control.end.path == field.end.path
                    && field.end.off.checked_add(OBJ.len_utf8()) == Some(control.end.off)
                    && (control.start.path == field.start.path && control.start.off.checked_add(OBJ.len_utf8()) == Some(field.start.off)
                        || control.start.path.last().checked_add(1) == Some(field.start.path.last())
                            && control.start.off == 0
                            && s.doc.para_at(&control.start).is_some_and(|para| para.section.is_none() && para.objects.len() == 1))
            })
    }) else {
        return Ok(None);
    };
    // Validate the unwrapped copy before changing the session. Locked or unsupported TOCs
    // must retain their original content controls.
    let mut prepared = Session::new(s.doc.clone());
    for at in [&control.end, &control.start] {
        let end = at.off.checked_add(OBJ.len_utf8()).ok_or_else(|| failed("TOC control offset overflow"))?;
        prepared.doc.para_mut(at.story, &at.path)?.delete(at.off, end)?;
    }
    Ok(Some(prepared))
}

pub(super) fn refresh(s: &mut Session, v: &Value) -> CmdResult {
    let prepared = unwrap_gallery(s)?;
    let table = match admit(prepared.as_ref().unwrap_or(s))? {
        Admission::Keep(state) => return Ok(report(state)),
        Admission::Refresh(table) => table,
    };
    if let Some(prepared) = prepared {
        s.doc = prepared.doc;
    }
    let sections: Vec<_> = s.doc.sections().into_iter().map(|(_, section)| section.clone()).collect();
    // Detach the admitted tail before deletion joins it onto the TOC's start paragraph.
    // Keep its formatting and section after the regenerated entries.
    let mut kept_style = None;
    if let Some(end) = table.split_end {
        let mark = s.doc.para_at(&end).ok_or_else(|| failed("TOC end paragraph is missing"))?.mark.clone();
        let off = end.off.checked_add(OBJ.len_utf8()).ok_or_else(|| failed("TOC field offset overflow"))?;
        let tail = s.doc.split_paragraph(&Pos { off, ..end })?;
        let para = s.doc.para_mut(tail.story, &tail.path)?;
        para.mark = mark;
        if para.props.style.as_deref().is_some_and(|style| style.starts_with("TOC") && style != "TOCHeading") {
            // A detached tail is not an entry for the TOC generator to replace. A page break
            // drops the style; other content gets it back after the entries.
            let style = para.props.style.take();
            if para.text != "\u{000c}" {
                kept_style = style;
            }
            para.touch();
        }
    }
    update_toc(s)?;
    restore_marks(s, table.start, &table.marks)?;
    let restyled = kept_style.is_some();
    if let Some(style) = kept_style {
        let index = toc_range(s).ok_or_else(|| failed("refreshed TOC is missing"))?.1 + 1;
        let para = s.doc.para_mut(StoryRef::Body, &wordcraft_doc::Path::top(index))?;
        para.props.style = Some(style);
        para.touch();
    }
    if s.doc.sections().into_iter().map(|(_, section)| section.clone()).collect::<Vec<_>>() != sections {
        return Err(failed("TOC refresh changed section properties"));
    }
    // Page references can reflow after regeneration. Check the printed result rather than
    // assuming the generator's two passes have settled; an error rolls back this command.
    let markup = crate::cmd::file::export_options(s, v);
    let opts =
        wordcraft_layout::LayoutOptions { hide_deleted: !markup.markup, comment_balloons: markup.markup && markup.comments, ..Default::default() };
    let print = crate::print_fields::prepare(&s.doc, &opts).map_err(CmdError::Failed)?;
    let printed = Session::new(print.doc);
    let entries = toc_entries(&printed, &table.code);
    let Some((start, end)) = toc_range(&printed) else { return Err(failed("refreshed TOC is missing")) };
    if start != table.start || end.saturating_sub(start) != entries.len() + usize::from(restyled) {
        return Err(failed("TOC entry boundaries did not settle"));
    }
    let no_pages = table.code.has('n').then(|| table.code.arg('n').and_then(level_range).unwrap_or((1, 9)));
    let sep = table.code.arg('p').unwrap_or("\t");
    for (i, entry) in entries.iter().enumerate() {
        let page = print
            .layout
            .caret(&Pos::new(StoryRef::Body, entry.path.clone(), entry.lead))
            .and_then(|caret| print.layout.pages.get(caret.page))
            .ok_or_else(|| failed("TOC heading has no printed page"))?;
        let label = sections.get(page.section).map_or_else(|| page.number.to_string(), |section| section.page_num_format.format(page.number));
        let show_page = no_pages.is_none_or(|(a, b)| !(a..=b).contains(&(entry.level + 1)));
        let expected = if show_page { format!("{}{sep}{label}", entry.text) } else { entry.text.clone() };
        if printed.doc.body.get(start + 1 + i).and_then(|block| block.as_para()).is_none_or(|para| para.plain_text() != expected) {
            return Err(failed("TOC page numbers did not settle in the final print layout"));
        }
    }
    Ok(report(RefreshState::Refreshed))
}

#[cfg(test)]
mod tests;
