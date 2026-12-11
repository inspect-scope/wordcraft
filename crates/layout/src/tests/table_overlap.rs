use crate::{Arc, Block, DocLayout, Document, Path, Placed, Rect, StoryRef};
use wordcraft_doc::para::Anchor;
use wordcraft_doc::props::{HeightRule, LineSpacing, TableFloat};
use wordcraft_doc::{PartKind, Table, para_block};

#[derive(Clone, Copy, Debug)]
enum Policy {
    Allow,
    Forbid,
}

const POLICIES: [(Policy, Policy); 4] =
    [(Policy::Forbid, Policy::Allow), (Policy::Allow, Policy::Forbid), (Policy::Forbid, Policy::Forbid), (Policy::Allow, Policy::Allow)];

const TABLE_WIDTH: f32 = 160.0;
const TABLE_POSITION: f32 = 72.0;

fn floating_table(label: &str, policy: Policy, anchor: Anchor) -> Arc<Block> {
    let mut table = Table::new(1, 1, TABLE_WIDTH);
    table.props.width = Some(TABLE_WIDTH);
    table.props.fixed = true;
    table.props.cell_margins = Some([0.0; 4]);
    table.props.float = Some(TableFloat {
        h_rel: Anchor::Page,
        v_rel: anchor,
        x: TABLE_POSITION,
        y: if anchor == Anchor::Page { TABLE_POSITION } else { 0.0 },
        overlap: matches!(policy, Policy::Allow),
        ..Default::default()
    });
    table.rows[0].props.height = Some(48.0);
    table.rows[0].props.height_rule = HeightRule::Exact;
    table.rows[0].cells[0].blocks = vec![para_block(wordcraft_doc::Paragraph::with_text(label, Default::default()))];
    Arc::new(Block::Table(table))
}

fn anchor_gap() -> Arc<Block> {
    let mut para = wordcraft_doc::Paragraph::new();
    para.props.line_spacing = Some(LineSpacing::Exactly(8.0));
    para.props.space_before = Some(0.0);
    para.props.space_after = Some(0.0);
    para_block(para)
}

fn pair(first: Policy, second: Policy) -> Vec<Arc<Block>> {
    vec![floating_table("Alpha", first, Anchor::Paragraph), anchor_gap(), floating_table("Beta", second, Anchor::Paragraph), anchor_gap()]
}

fn document() -> Document {
    let mut doc = Document::new();
    doc.styles.default_chr.font = Some(super::WRAP_TEST_FONT.into());
    doc
}

fn cell_rect(layout: &DocLayout, story: StoryRef, path: &[u32]) -> Rect {
    let cells: Vec<_> = layout
        .pages
        .iter()
        .flat_map(|page| page.items.iter().chain(&page.header))
        .filter_map(|item| match item {
            Placed::Cell { rect, table, story: owner, .. } if *owner == story && table == &Path(path.to_vec()) => Some(*rect),
            _ => None,
        })
        .collect();
    assert_eq!(cells.len(), 1, "one retained cell at {story:?}/{path:?}");
    cells[0]
}

fn assert_policy(first: Rect, second: Rect, policies: (Policy, Policy)) {
    if matches!(policies, (Policy::Allow, Policy::Allow)) {
        assert!(first.intersects(&second), "allowed pair must keep its anchors: {first:?}, {second:?}");
        return;
    }
    assert!(!first.intersects(&second), "either table forbids overlap: {policies:?}, {first:?}, {second:?}");
    assert!(second.y >= first.bottom() - 0.01, "later table follows the earlier table: {first:?}, {second:?}");
}

#[test]
fn body_float_overlap_policy() {
    for policies in POLICIES {
        let mut doc = document();
        doc.body = pair(policies.0, policies.1);
        let layout = super::lay(&doc);
        assert_eq!(layout.pages.len(), 1);
        assert_policy(cell_rect(&layout, StoryRef::Body, &[0]), cell_rect(&layout, StoryRef::Body, &[2]), policies);
    }
}

#[test]
fn cell_float_overlap_policy() {
    for policies in POLICIES {
        let mut outer = Table::new(1, 1, 400.0);
        outer.rows[0].cells[0].blocks = pair(policies.0, policies.1);
        let mut doc = document();
        doc.body = vec![Arc::new(Block::Table(outer))];
        let layout = super::lay(&doc);
        assert_eq!(layout.pages.len(), 1);
        assert_policy(cell_rect(&layout, StoryRef::Body, &[0, 0, 0, 0]), cell_rect(&layout, StoryRef::Body, &[0, 0, 0, 2]), policies);
    }
}

#[test]
fn header_float_overlap_policy() {
    for policies in POLICIES {
        let mut doc = document();
        let header = doc.add_part(PartKind::Header, vec![floating_table("Alpha", policies.0, Anchor::Page)]);
        doc.last_section.headers.default = Some(header);
        doc.body = vec![floating_table("Beta", policies.1, Anchor::Page), anchor_gap()];
        let layout = super::lay(&doc);
        assert_eq!(layout.pages.len(), 1);
        assert_policy(cell_rect(&layout, StoryRef::Part(header), &[0]), cell_rect(&layout, StoryRef::Body, &[0]), policies);
    }
}
