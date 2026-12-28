//! D.5: exercise public senders. Only saved-attempt setup uses historical transport.
use super::*;
use db_worker::sync_push::{push_pending, PushError};

fn assert_held(world: &mut World) {
    let w = &world.founder.worker;
    let dir = tempfile::tempdir().unwrap();
    let uploads = Uploads::honest(&world.founder.artifacts);
    let tables = [
        "SELECT * FROM sync_counter_register",
        "SELECT * FROM sync_outbox ORDER BY op_seq",
        "SELECT * FROM sync_artifacts",
        "SELECT * FROM sync_base",
    ];
    let before = tables.map(|sql| snapshot(w, sql));
    assert!(!before[1].is_empty());
    let calls = world.service.calls.clone();
    let head = world.service.log.head_seq();
    let device = world.a.device();
    for transport in [None, Some(&uploads as &dyn ArtifactTransport)] {
        assert!(matches!(
            push_pending(w, &mut world.service, &device, &world.founder.witness),
            Err(PushError::Unsupported)
        ));
        // A direct rebase can probe an Approved entry with log.push too.
        assert!(matches!(
            db_worker::sync_rebase::prepare_rebase(
                w,
                &mut world.service,
                &device,
                &dir.path().join("probe")
            ),
            Err(db_worker::sync_rebase::PrepareError::Push(
                PushError::Unsupported
            ))
        ));
        assert_eq!(
            db_worker::sync_loop::step_with(
                w,
                &mut world.service,
                transport,
                &device,
                &world.founder.witness,
                &dir.path().join("held"),
                &|| true,
            )
            .unwrap_err(),
            Stop::CannotSendYet
        );
        assert_eq!(world.service.calls, calls);
        assert_eq!(world.service.log.head_seq(), head);
        assert_eq!((uploads.reads.get(), uploads.puts.get()), (0, 0));
        assert_eq!(tables.map(|sql| snapshot(w, sql)), before);
    }
}

fn start(world: &World) -> SourceBatchId {
    let batch = SourceBatchId::new();
    world
        .founder
        .worker
        .dispatch(meta(), create_batch(batch))
        .unwrap();
    batch
}

fn close(world: &World, batch_id: SourceBatchId, status: &str) {
    let w = &world.founder.worker;
    let (total, committed, flagged) = w.staged_commit_tally(batch_id.as_uuid()).unwrap();
    w.finish_import(
        meta(),
        WriteCommand::UpdateBatchState {
            batch_id,
            status: status.into(),
            staged_count: i64::from(total),
            committed_count: i64::from(committed),
            skipped_count: i64::from(flagged),
        },
        w.import_revision(batch_id.as_uuid()).unwrap(),
    )
    .unwrap();
}

#[test]
fn empty_failed_and_finished_unqualified_inputs_cannot_send() {
    for status in ["failed", "staged"] {
        let mut world = World::new();
        let batch = start(&world);
        assert_held(&mut world);
        close(&world, batch, status);
        assert_held(&mut world);
    }
}

#[test]
fn qualified_workflow_and_explicit_finish_both_hold_the_whole_run() {
    let mut world = World::new();
    world
        .founder
        .worker
        .import_attachment(PDF, None, None)
        .unwrap();
    let batch = start(&world);
    commit_row(&world.founder, batch, (1, -450));
    finish_batch(&world.founder.worker, batch);
    assert_held(&mut world);
    close(&world, batch, "committed");
    assert_held(&mut world);
    let w = &world.founder.worker;
    assert!(w
        .stage_parsed_batch(
            batch.as_uuid(),
            &parsed_rows(&[(2, -900)]),
            world.founder.account.as_uuid()
        )
        .is_err());
    assert_eq!(count(w, "source_records"), 1);
    assert_eq!(
        w.read_connection()
            .unwrap()
            .execute("UPDATE private_imports SET revision=revision+1", [])
            .unwrap(),
        1
    );
    assert_held(&mut world);
}

#[test]
fn historical_approved_and_bound_imports_cannot_retry_or_confirm() {
    for bound in [false, true] {
        let mut world = historical_world();
        upload(&world.founder.worker, &[]);
        assert_held(&mut world);
        world.service.faults.lose_answer = !bound;
        world.service.faults.omit = bound.then_some(1);
        send(&mut world, None).0.unwrap_err();
        assert_eq!(
            states(&world.founder.worker)[0].1,
            if bound { "Bound" } else { "Approved" }
        );
        world.service.faults = Faults::default();
        assert_held(&mut world);
    }
}
