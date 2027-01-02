//! Remote-landing tests: convergence.

use super::*;

/// [`step`], now and then pruning the server's log. Separate from [`step`] so
/// the saved seeds of the other tests keep generating the cases they were
/// shrunk from.
fn pruning_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        26 => step(),
        1 => Just(Step::Prune),
    ]
}

/// [`step`], now and then placing a part.
fn placing_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        9 => step(),
        1 => (0..2usize, any::<u64>()).prop_map(|(c, s)| Step::Place(c, s)),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(48), ..ProptestConfig::default() })]

    /// I2: two editors applying each other's changes in any interleaving,
    /// with gestures in progress and landings prepared off the frame while
    /// the editor moves on, end at the server's document; and every landing
    /// matches a full rebuild of what it landed.
    #[test]
    fn two_editors_converge_in_any_interleaving(steps in prop::collection::vec(step(), 1..120)) {
        run(&steps);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(24), ..ProptestConfig::default() })]

    /// The same convergence with parts placed under the next free reference, so the server
    /// renumbers the ones two editors place alike.
    #[test]
    fn two_editors_converge_while_placing_parts(
        steps in prop::collection::vec(placing_step(), 1..120)
    ) {
        run(&steps);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(24), ..ProptestConfig::default() })]

    /// The same convergence while the server prunes its log now and then.
    #[test]
    fn two_editors_converge_across_prunes(steps in prop::collection::vec(pruning_step(), 1..120)) {
        run(&steps);
    }
}

#[test]
fn regression_seed_1_move_delete_grab() {
    use Step::*;
    run(&[
        Move(0, 0),
        Delete(0, 15472275050790329383),
        Grab(0, 37052383218036),
        Delete(1, 5259695262453591536),
    ]);
}

#[test]
fn regression_seed_2_redo_addsheet_value() {
    use Step::*;
    run(&[
        Move(1, 0),
        AddSheet(0),
        Grab(1, 0),
        Redo(0),
        Save(0),
        Grab(1, 0),
        Redo(0),
        AddSheet(1),
        Value(1, 0),
        Send(0),
        CatchUp(1),
    ]);
}

#[test]
fn regression_seed_3_delete_undo_move() {
    use Step::*;
    run(&[
        Delete(0, 2091543996365781887),
        Undo(0),
        AddSheet(0),
        Save(0),
        Send(0),
        Move(0, 14397971210868),
        CatchUp(0),
    ]);
}

#[test]
fn regression_seed_4_value_undo_marked() {
    use Step::*;
    run(&[Value(0, 0), Undo(0), SaveMarked(0), Undo(1)]);
}

#[test]
fn regression_seed_5_marked_value_send() {
    use Step::*;
    run(&[
        SaveMarked(1),
        Value(1, 0),
        Send(0),
        CatchUp(1),
        SaveMarked(1),
        Save(0),
    ]);
}

#[test]
fn regression_seed_6_marked_value_resend() {
    use Step::*;
    run(&[
        SaveMarked(1),
        Value(1, 0),
        Send(0),
        CatchUp(1),
        Send(1),
        CatchUp(1),
        SaveMarked(1),
    ]);
}

#[test]
fn regression_seed_7_delete_save_undo() {
    use Step::*;
    run(&[
        Delete(1, 11582805872986768261),
        Save(1),
        Undo(1),
        Delete(1, 3902313847340101868),
        Value(1, 69234678903659492),
        SaveMarked(1),
        Save(0),
    ]);
}

/// Both editors reroute J3's wire and mint the same bend node (its id is
/// derived from the path and the point). A's create is confirmed; B, caught
/// up on it, deletes J3 with its wires, and B's create and delete of that
/// node fold into one transaction. The delete must still travel: the node
/// exists on the server now.
#[test]
fn regression_seed_11_marked_send_drag_delete() {
    use Step::*;
    run(&[
        Move(0, 4192185692929680592),
        Move(1, 4315275435368888343),
        Save(0),
        SaveMarked(0),
        Send(0),
        Move(0, 4260326052949154961),
        Grab(1, 1151753374054319756),
        Grab(1, 4672252940560372303),
        Delete(1, 15934928848760636413),
        Grab(0, 0),
        Grab(0, 0),
        CatchUp(1),
    ]);
}

/// A deletes a part (with its wires) under B's queued moves of it, and B
/// lands the delete; A's undo creates the part again before B's moves
/// arrive, so the server applies them to it. B's landing of that create
/// must bring the part in with B's moves on it, not hold it back for them.
#[test]
fn regression_seed_12_undo_redo_across_catch_up() {
    use Step::*;
    run(&[
        Grab(1, 2652163094443067327),
        Delete(0, 7931478447826137799),
        Move(1, 0),
        Grab(1, 2958640823092137551),
        Save(0),
        Move(1, 109212805048809596),
        Move(0, 8386455918547016144),
        Delete(0, 10319992073024916302),
        Send(0),
        CatchUp(1),
        SaveMarked(1),
        Save(0),
        Value(1, 0),
        Send(0),
        CatchUp(1),
        CatchUp(0),
        Undo(0),
        CatchUp(0),
        SaveMarked(0),
        CatchUp(0),
        Redo(1),
        SaveMarked(0),
        Move(0, 0),
        Undo(0),
        Save(0),
        Send(0),
        CatchUp(1),
    ]);
}

/// A and B drag the same part. A's landing repairs a wire by freeing its
/// ends, making free nodes (held while A's write of the wire is unanswered);
/// A's next drag deletes them before any outbox holds them. The server makes
/// the same repair on A's earlier transaction, so the nodes come back as a
/// create while A's requeued wire write is unanswered. A must land them: the
/// repair's hold protects only what the document has.
#[test]
fn regression_seed_13_marked_delete_drag_nodes() {
    use Step::*;
    run(&[
        Move(1, 16842044274003404882),
        Move(0, 10504962319894069782),
        Save(1),
        Move(0, 4502894434282380486),
        Delete(0, 116814642),
        SaveMarked(0),
        CatchUp(0),
        Send(1),
        Move(0, 339723264014071470),
        Grab(0, 17554360927432888319),
        Grab(0, 94283499153848761),
        Send(0),
        Save(0),
        CatchUp(0),
        Move(0, 777188547471425375),
        SaveMarked(0),
    ]);
}

/// The shrunk case of a 2000-case run after seed 13's fix (cc 6c1637b9).
/// The drags leave U1's pin 5 exactly on the VIN power port with no wire
/// there, so every projection draws a naming stub on that pin. B's landing,
/// projected off the frame, and a full rebuild must draw the same stub, its
/// id included.
#[test]
fn regression_seed_14_landing_canvas() {
    use Step::*;
    run(&[
        Move(0, 3723),
        Delete(0, 6726612786227092075),
        Grab(0, 0),
        Grab(1, 0),
        Grab(0, 706382077940682),
        Save(0),
        Grab(1, 2945441710602538263),
        Move(0, 119578219),
        Send(0),
        Value(1, 4602031677618432612),
        Send(0),
        CatchUp(1),
        Grab(1, 1046489031851946966),
        Grab(1, 0),
        Move(0, 0),
        Move(1, 17957138733117732129),
        Send(0),
        CatchUp(1),
    ]);
}

/// The shrunk case of a 500-case run (cc 55ebcccd). A and
/// B drag the same part; both drags make bend nodes, two of them with the
/// same derived ids. B queues its drag, lands A's (those two nodes now on the
/// server), undoes its drag and marks the design. B's queued drag creates
/// nodes that exist, so the requeue's difference is taken without it. Merged
/// into it, the difference's deletes of those two nodes dropped its creates
/// of them and the rest went through: B's other two nodes reached the server,
/// which B's document no longer had. The requeue stands after what is queued.
#[test]
fn regression_seed_15_undo_catch_up_nodes() {
    use Step::*;
    run(&[
        Move(1, 5999123529234400507),
        Move(0, 4534499887008647967),
        Grab(1, 0),
        Undo(1),
        Save(0),
        Save(1),
        Grab(1, 8846238504081523915),
        Send(0),
        CatchUp(1),
        Undo(1),
        SaveMarked(1),
        CatchUp(1),
    ]);
}

/// A marked requeue deletes nodes confirmed from an earlier move. The
/// landing before the server answers must keep those nodes deleted.
#[test]
fn two_editors_converge_in_any_interleaving_after_a_requeued_delete() {
    use Step::*;
    run(&[
        Delete(1, 5988293513454679674),
        Delete(0, 10764840968874329168),
        Save(1),
        AddSheet(0),
        Send(1),
        AddSheet(0),
        Value(0, 1551511175230149246),
        Grab(1, 14052788248511619093),
        Move(0, 6351979858230619448),
        Save(0),
        AddSheet(0),
        Send(0),
        CatchUp(0),
        Grab(1, 1585998000642772647),
        SaveMarked(0),
        Delete(0, 15641281679952794220),
        Grab(1, 9230462808025099769),
        Send(0),
        SaveMarked(1),
        Send(0),
        Send(0),
        Send(0),
        Grab(0, 15502581617646240093),
        Grab(1, 17333703061994717364),
        Move(1, 2675229354367715618),
        CatchUp(0),
        Send(0),
        CatchUp(0),
        SaveMarked(0),
    ]);
}
