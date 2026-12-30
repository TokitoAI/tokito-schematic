//! Remote-landing tests: glow.

use super::*;

#[test]
fn a_remote_change_lands_in_place_keeping_view_selection_and_undo() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    // A has an undo step, a selection and a camera of its own.
    assert!(drag(&mut clients[0].editor.core, r1, 1));
    clients[0].editor.restore_projection_from_core();
    clients[0].editor.selected_syms.insert(r1.into_uuid());
    clients[0].editor.viewport.pan = egui::vec2(123.0, -45.0);
    clients[0].editor.viewport.zoom = 1.7;
    let undo_len = clients[0].editor.core.undo_len();
    publish(&mut clients, &mut server, 0);
    // B moves another part.
    assert!(drag(&mut clients[1].editor.core, r2, 2));
    let moved = position(&clients[1].editor.core, r2);
    publish(&mut clients, &mut server, 1);

    let a = &mut clients[0].editor;
    assert_eq!(position(&a.core, r2), moved, "the change landed");
    assert_eq!(a.viewport.pan, egui::vec2(123.0, -45.0));
    assert_eq!(a.viewport.zoom, 1.7);
    assert!(a.selected_syms.contains(&r1.into_uuid()));
    assert_eq!(
        a.core.undo_len(),
        undo_len,
        "remote changes never enter the undo stack"
    );
    assert_eq!(
        a.symbols
            .iter()
            .find(|s| s.uid == r2.into_uuid())
            .map(|s| s.pos),
        moved.map(|p| egui::pos2(p.x as f32, p.y as f32)),
        "the canvas shows it"
    );
    assert!(
        a.core.take_captured_edits().is_empty(),
        "never captured as A's own edit"
    );
}

/// ux-plan §2.6 (13 Dec): a change in view glows at once for 1.2 s; one
/// out of view glows once when it first comes into view, within 10 min;
/// deferred glows are capped, the oldest dropped.
#[test]
fn remote_changes_glow_now_or_when_first_seen() {
    use crate::engine::editor::RemoteGlow;
    let seen = Uuid::from_u128(1);
    let away = Uuid::from_u128(2);
    let late = Uuid::from_u128(3);
    let mut glow = RemoteGlow::default();
    glow.landed([(seen, None), (away, None)], 10.0);
    let in_view = |visible: &'static [Uuid]| move |id: Uuid| visible.contains(&id);
    const SEEN: &[Uuid] = &[Uuid::from_u128(1)];
    let now = glow.frame(10.0, in_view(SEEN));
    assert_eq!(now.iter().map(|g| g.id).collect::<Vec<_>>(), vec![seen]);
    assert_eq!(now[0].strength, 1.0);
    assert!(
        glow.frame(11.3, in_view(SEEN)).is_empty(),
        "1.2 s, then quiet"
    );
    // `away` comes into view five minutes later: it glows then, once.
    const AWAY: &[Uuid] = &[Uuid::from_u128(1), Uuid::from_u128(2)];
    let now = glow.frame(310.0, in_view(AWAY));
    assert_eq!(now.iter().map(|g| g.id).collect::<Vec<_>>(), vec![away]);
    assert!(glow.frame(312.0, in_view(AWAY)).is_empty());
    assert!(glow.is_empty());
    // Past 10 min an unseen change no longer glows.
    glow.landed([(late, None)], 400.0);
    glow.frame(400.0, in_view(&[]));
    const LATE: &[Uuid] = &[Uuid::from_u128(3)];
    assert!(glow.frame(1_001.0, in_view(LATE)).is_empty());
    // At most 12 deferred, the oldest dropped.
    for n in 0..20u128 {
        glow.landed([(Uuid::from_u128(100 + n), None)], 2_000.0 + n as f64);
        glow.frame(2_000.0 + n as f64, in_view(&[]));
    }
    let everything = |_| true;
    let shown: Vec<u128> = glow
        .frame(2_100.0, everything)
        .iter()
        .map(|g| g.id.as_u128())
        .collect();
    assert_eq!(shown, (108..120).collect::<Vec<_>>());
}

/// T3.3 S1 (ux §2.6): one name tag per person per 3 s; a person nobody
/// names is never tagged.
#[test]
fn one_tag_per_person_per_three_seconds() {
    use crate::engine::editor::RemoteGlow;
    let (a, b, c, d) = (
        Uuid::from_u128(1),
        Uuid::from_u128(2),
        Uuid::from_u128(3),
        Uuid::from_u128(4),
    );
    let x = Uuid::from_u128(0xB1);
    let mut glow = RemoteGlow::default();
    glow.landed([(a, Some(x))], 0.0);
    assert!(
        glow.frame(0.0, |_| true)[0].tag,
        "the first change is tagged"
    );
    glow.landed([(b, Some(x))], 1.0);
    let now = glow.frame(1.0, |_| true);
    let b_glow = now.iter().find(|g| g.id == b).unwrap();
    assert!(!b_glow.tag, "the same person, 1 s later: no second tag");
    glow.landed([(c, Some(x))], 3.5);
    let now = glow.frame(3.5, |_| true);
    assert!(now.iter().find(|g| g.id == c).unwrap().tag, "3 s passed");
    glow.landed([(d, None)], 10.0);
    let now = glow.frame(10.0, |_| true);
    assert!(
        !now.iter().find(|g| g.id == d).unwrap().tag,
        "unknown: never"
    );
}

/// T3.4 U1: what my own undo took back glows once with no author and no
/// tag, under the same caps and timing as a teammate's change.
#[test]
fn mine_glows_have_no_author_and_obey_the_caps() {
    use crate::engine::editor::RemoteGlow;
    let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let x = Uuid::from_u128(0xB1);
    let mut glow = RemoteGlow::default();
    glow.mine([a], 0.0);
    glow.landed([(b, Some(x))], 0.0);
    let now = glow.frame(0.0, |_| true);
    let of = |id: Uuid| now.iter().find(|g| g.id == id).unwrap();
    assert!(
        of(a).mine && of(a).by.is_none() && !of(a).tag,
        "mine: no name"
    );
    assert!(!of(b).mine && of(b).by == Some(x), "theirs stays theirs");
    assert_ne!(of(a).batch, of(b).batch, "its own batch");
    assert_eq!(of(a).strength, 1.0);
    assert!(
        glow.frame(1.3, |_| true).is_empty(),
        "1.2 s, then quiet, like any glow"
    );
    // Out of view, my own undo waits at most MINE_DEFER_MAX for the glide.
    assert_eq!(RemoteGlow::MINE_DEFER_MAX, 1.0);
    let (soon, late) = (Uuid::from_u128(100), Uuid::from_u128(101));
    glow.mine([soon, late], 10.0);
    assert!(glow.frame(10.0, |_| false).is_empty(), "not in view yet");
    let seen = glow.frame(10.5, |id| id == soon);
    assert_eq!(seen.len(), 1, "in view at +0.5 s: it glows");
    assert_eq!(seen[0].id, soon);
    assert!(
        glow.frame(11.5, |_| true).iter().all(|g| g.id != late),
        "not in view until +1.5 s: it never glows"
    );
    // A teammate's landing still waits for as long as it is fresh.
    let theirs = Uuid::from_u128(200);
    glow.landed([(theirs, Some(x))], 20.0);
    assert!(glow.frame(20.0, |_| false).is_empty());
    assert_eq!(glow.frame(21.5, |_| true).len(), 1, "a teammate's defers");
    // Past MAX_SEPARATE items it is one batch like any other (the overlay
    // draws it as a region).
    let mut many = RemoteGlow::default();
    many.mine((0..20u128).map(Uuid::from_u128), 0.0);
    let now = many.frame(0.0, |_| true);
    assert_eq!(now.len(), 20);
    assert!(now.iter().all(|g| g.mine && g.batch == now[0].batch));
}

/// T3.3 S1 review F4: the name tag rule runs at every glow start, so a
/// batch's later glow (it came into view later) does not tag again within
/// 3 s of the person's last tag.
#[test]
fn a_later_glow_of_one_batch_is_not_tagged_again_within_three_seconds() {
    use crate::engine::editor::RemoteGlow;
    let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let x = Uuid::from_u128(0xB1);
    let mut glow = RemoteGlow::default();
    glow.landed([(a, Some(x)), (b, Some(x))], 100.0);
    let now = glow.frame(100.0, |id| id == a);
    assert!(now.iter().find(|g| g.id == a).unwrap().tag);
    // `b` scrolls into view after `a`'s glow ended, 1.5 s after the tag.
    let now = glow.frame(101.5, |_| true);
    let b_glow = now.iter().find(|g| g.id == b).expect("b glows");
    assert!(!b_glow.tag, "1.5 s after x's last tag");
    // Once 3 s have passed a later start is tagged again.
    glow.landed([(Uuid::from_u128(3), Some(x))], 110.0);
    let now = glow.frame(110.0, |_| true);
    assert!(now.iter().find(|g| g.id == Uuid::from_u128(3)).unwrap().tag);
}

/// T3.3 S1 review F4: exactly 3 s after a person's last tag is time enough.
#[test]
fn a_tag_exactly_three_seconds_after_the_last_is_shown() {
    use crate::engine::editor::RemoteGlow;
    let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let x = Uuid::from_u128(0xB1);
    let mut glow = RemoteGlow::default();
    glow.landed([(a, Some(x))], 0.0);
    assert!(glow.frame(0.0, |_| true)[0].tag);
    glow.landed([(b, Some(x))], 3.0);
    let now = glow.frame(3.0, |_| true);
    assert!(now.iter().find(|g| g.id == b).unwrap().tag);
}

/// T3.3 S1 review F5: the batches kept for tagging are capped.
#[test]
fn the_batches_kept_for_tagging_are_capped() {
    use crate::engine::editor::RemoteGlow;
    let x = Uuid::from_u128(0xB1);
    let mut glow = RemoteGlow::default();
    for n in 0..100u128 {
        glow.landed([(Uuid::from_u128(1_000 + n), Some(x))], n as f64);
    }
    assert!(glow.batch_count() <= 28, "{}", glow.batch_count());
}

/// E6b item 5: the server's renumber of my create lands in place and raises
/// nothing: no glow, no name.
#[test]
fn my_renumbered_part_lands_without_a_glow() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let at = position(&clients[0].editor.core, r1).unwrap();
    let used: Vec<String> = symbols(&clients[0].editor.core)
        .into_iter()
        .map(|s| reference_of(&clients[0].editor.core, s))
        .collect();
    let next = crate::ops::refdes::next_free("R", used.iter().map(String::as_str));
    let (prefix, n) = crate::ops::refdes::split(&next).unwrap();
    let to = format!("{prefix}{}", n + 1);
    let b_new = SymbolId::new(Uuid::from_u128(0xB001));
    assert!(place_like(
        &mut clients[0].editor.core,
        r1,
        &next,
        0xA001,
        Point::new(at.x + 6_000, at.y + 6_000)
    )
    .is_some());
    assert!(place_like(
        &mut clients[1].editor.core,
        r1,
        &next,
        0xB001,
        Point::new(at.x + 9_000, at.y + 6_000)
    )
    .is_some());
    clients[1].save();
    publish(&mut clients, &mut server, 0);
    while clients[1].sent < clients[1].queue.len() {
        clients[1].send(&mut server);
    }
    clients[1].receive(&server);
    let landed = land(&mut clients[1].editor).expect("the renumber lands");
    assert_eq!(reference_of(&clients[1].editor.core, b_new), to);
    assert!(!landed.changed.contains(&SchematicKey::Symbol(b_new)));
    assert!(!landed.by.contains_key(&SchematicKey::Symbol(b_new)));
    assert!(clients[1]
        .editor
        .landed_canvas_ids(&landed)
        .iter()
        .all(|(id, _)| *id != b_new.into_uuid()));
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}
