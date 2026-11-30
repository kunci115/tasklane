//! The cleaning pass against a real Postgres and a fake Docker: plans are stored, protected things survive,
//! a failure does not stop the pass and only one pass runs at a time.

mod common;

use std::time::Duration;

use sqlx::{PgPool, Row};
use tasklane_orchestrator::gc::{
    run_pass, ContainerRef, DockerApi, FakeDocker, GcMode, ImageRow, PassOpts, PassOutcome, Policy,
    Scope, VolumeRow, LOCK_KEY,
};

const NOW: i64 = 1_800_000_000;
const DAY: i64 = 86_400;

fn img(id: &str, repo: &str, tag: &str, age_days: i64) -> ImageRow {
    ImageRow {
        id: format!("sha256:{id}"),
        repo: repo.into(),
        tag: tag.into(),
        size: 1_000,
        created: NOW - age_days * DAY,
        in_use: false,
    }
}

/// app:t0 .. app:t7 (t0 newest), so t5, t6 and t7 are superseded under keep 5.
fn fake_with_eight_tags() -> FakeDocker {
    let f = FakeDocker::default();
    f.with(|s| {
        s.images = (0..8)
            .map(|n| img(&format!("a{n}"), "app", &format!("t{n}"), 10 + n))
            .collect()
    });
    f
}

fn opts(execute: bool, scope: Scope) -> PassOpts {
    let mut o = PassOpts::new(execute, scope, "manual");
    o.pause = Duration::ZERO;
    o.now = Some(NOW);
    o
}

async fn statuses(pool: &PgPool, run: i64) -> Vec<(String, String)> {
    sqlx::query("SELECT ref, status FROM gc_items WHERE run_id = $1 ORDER BY ord")
        .bind(run)
        .fetch_all(pool)
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get("ref"), r.get("status")))
        .collect()
}

async fn ran(o: PassOutcome) -> tasklane_orchestrator::gc::PassResult {
    match o {
        PassOutcome::Ran(r) => r,
        other => panic!("the pass did not run: {other:?}"),
    }
}

async fn audit_count(pool: &PgPool, action: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = $1")
        .bind(action)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_dry_pass_stores_the_plan_and_deletes_nothing() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let f = fake_with_eight_tags();
    let r = ran(run_pass(
        &pool,
        &f,
        &Policy::default(),
        &opts(false, Scope::Safe),
        None,
    )
    .await
    .unwrap())
    .await;
    assert_eq!(r.status, "planned");
    assert_eq!((r.planned, r.deleted), (3, 0));
    assert!(f.calls().is_empty(), "dry deletes nothing");
    assert_eq!(f.with(|s| s.images.len()), 8);
    let items = statuses(&pool, r.run_id).await;
    assert_eq!(items.len(), 3);
    assert!(items.iter().all(|(_, s)| s == "planned"));
    let (executed, status, bytes): (bool, String, i64) =
        sqlx::query_as("SELECT executed, status, planned_bytes FROM gc_runs WHERE id = $1")
            .bind(r.run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!executed);
    assert_eq!((status.as_str(), bytes), ("planned", 3_000));
    assert_eq!(audit_count(&pool, "gc.planned").await, 1);
    assert_eq!(audit_count(&pool, "gc.deleted").await, 0);
}

#[tokio::test]
async fn an_executed_pass_deletes_the_plan_oldest_first_and_records_it() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let f = fake_with_eight_tags();
    let r = ran(run_pass(
        &pool,
        &f,
        &Policy::default(),
        &opts(true, Scope::Safe),
        None,
    )
    .await
    .unwrap())
    .await;
    assert_eq!(r.status, "done");
    assert_eq!((r.planned, r.deleted, r.skipped, r.failed), (3, 3, 0, 0));
    assert_eq!(
        f.calls(),
        vec!["rmi sha256:a7", "rmi sha256:a6", "rmi sha256:a5"]
    );
    assert!(statuses(&pool, r.run_id)
        .await
        .iter()
        .all(|(_, s)| s == "deleted"));
    assert_eq!(audit_count(&pool, "gc.deleted").await, 3);
    // a second pass finds nothing more to do
    let again = ran(run_pass(
        &pool,
        &f,
        &Policy::default(),
        &opts(true, Scope::Safe),
        None,
    )
    .await
    .unwrap())
    .await;
    assert_eq!((again.planned, again.status.as_str()), (0, "done"));
}

#[tokio::test]
async fn an_item_that_became_protected_after_the_plan_is_skipped_not_deleted() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let f = fake_with_eight_tags();
    // a container made from app:t5 (id a5) shows up while the first delete runs, after the plan was made
    f.with(|s| {
        s.spawn_at = Some((
            1,
            ContainerRef {
                id: "c1".into(),
                name: "late".into(),
                image_id: "sha256:a5".into(),
                image_name: "app:t5".into(),
                volumes: vec![],
            },
        ))
    });
    let r = ran(run_pass(
        &pool,
        &f,
        &Policy::default(),
        &opts(true, Scope::Safe),
        None,
    )
    .await
    .unwrap())
    .await;
    assert_eq!((r.deleted, r.skipped, r.failed), (2, 1, 0));
    assert!(
        !f.calls().iter().any(|c| c.contains("a5")),
        "calls: {:?}",
        f.calls()
    );
    assert!(f.with(|s| s.images.iter().any(|i| i.id == "sha256:a5")));
    let items = statuses(&pool, r.run_id).await;
    assert_eq!(items[2], ("sha256:a5".to_string(), "skipped".to_string()));
    assert_eq!(audit_count(&pool, "gc.skipped").await, 1);
    let why: String = sqlx::query_scalar("SELECT error FROM gc_items WHERE ref = 'sha256:a5'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(why.contains("used by a container"), "{why}");
}

#[tokio::test]
async fn a_failed_delete_is_recorded_and_the_pass_goes_on() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let f = fake_with_eight_tags();
    f.with(|s| s.failures = vec![("sha256:a7".into(), "device or resource busy".into())]);
    let r = ran(run_pass(
        &pool,
        &f,
        &Policy::default(),
        &opts(true, Scope::Safe),
        None,
    )
    .await
    .unwrap())
    .await;
    assert_eq!((r.deleted, r.failed), (2, 1));
    assert_eq!(r.status, "partial");
    let items = statuses(&pool, r.run_id).await;
    assert_eq!(items[0].1, "failed");
    assert_eq!(items[1].1, "deleted");
    let err: String = sqlx::query_scalar("SELECT error FROM gc_items WHERE ref = 'sha256:a7'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(err, "device or resource busy");
}

#[tokio::test]
async fn while_one_pass_holds_the_lock_another_does_nothing() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let f = fake_with_eight_tags();
    // another daemon is in the middle of a pass: its connection holds the lock
    let mut other = pool.acquire().await.unwrap();
    let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(LOCK_KEY)
        .fetch_one(&mut *other)
        .await
        .unwrap();
    assert!(got);
    let out = run_pass(
        &pool,
        &f,
        &Policy::default(),
        &opts(true, Scope::Safe),
        None,
    )
    .await
    .unwrap();
    assert_eq!(out, PassOutcome::Busy);
    assert!(f.calls().is_empty());
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM gc_runs")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(runs, 0);
    // when it lets go the next pass runs, and lets go again afterwards
    let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(LOCK_KEY)
        .execute(&mut *other)
        .await
        .unwrap();
    drop(other);
    let r = ran(run_pass(
        &pool,
        &f,
        &Policy::default(),
        &opts(true, Scope::Safe),
        None,
    )
    .await
    .unwrap())
    .await;
    assert_eq!(r.deleted, 3);
    let r2 = run_pass(
        &pool,
        &f,
        &Policy::default(),
        &opts(true, Scope::Safe),
        None,
    )
    .await
    .unwrap();
    assert!(
        matches!(r2, PassOutcome::Ran(_)),
        "the lock must not stay held after a pass"
    );
}

#[tokio::test]
async fn the_all_scope_prunes_cache_and_removes_old_anonymous_volumes_only() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let f = FakeDocker::default();
    let anon = "ab".repeat(32);
    f.with(|s| {
        s.build_cache.total = 90_000_000_000;
        s.build_cache.reclaimable = 80_000_000_000;
        s.volumes = vec![
            VolumeRow {
                name: anon.clone(),
                size: 100,
                created: NOW - 30 * DAY,
                used_by: vec![],
            },
            VolumeRow {
                name: "app-pgdata".into(),
                size: 9_000,
                created: NOW - 90 * DAY,
                used_by: vec![],
            },
            VolumeRow {
                name: "cd".repeat(32),
                size: 100,
                created: NOW - 30 * DAY,
                used_by: vec![],
            },
        ];
        // the third volume is mounted by a stopped container
        s.containers = vec![ContainerRef {
            id: "c".into(),
            name: "old-test".into(),
            image_id: "sha256:zz".into(),
            image_name: "x".into(),
            volumes: vec!["cd".repeat(32)],
        }];
    });
    // a safe pass touches neither
    let safe = ran(run_pass(
        &pool,
        &f,
        &Policy::default(),
        &opts(true, Scope::Safe),
        None,
    )
    .await
    .unwrap())
    .await;
    assert_eq!(safe.planned, 0);
    assert!(f.calls().is_empty());
    let r = ran(
        run_pass(&pool, &f, &Policy::default(), &opts(true, Scope::All), None)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!((r.planned, r.deleted), (2, 2));
    let calls = f.calls();
    assert_eq!(calls[0], "prune 168h keep 30000000000");
    assert_eq!(calls[1], format!("volume rm {anon}"));
    assert_eq!(
        calls.len(),
        2,
        "the named volume and the one a container holds stay"
    );
    assert_eq!(f.with(|s| s.volumes.len()), 2);
    let report: serde_json::Value = sqlx::query_scalar("SELECT report FROM gc_runs WHERE id = $1")
        .bind(r.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(report["volumes_report_only"][0][0], "app-pgdata");
}

#[tokio::test]
async fn a_safe_pass_removes_the_leftover_volumes_once_switched_on_and_no_other_volume() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let f = FakeDocker::default();
    let anon = "ab".repeat(32);
    f.with(|s| {
        s.volumes = vec![
            VolumeRow {
                name: anon.clone(),
                size: 100,
                created: NOW - 2 * DAY,
                used_by: vec![],
            },
            // a few hours old: the CI job that made it may still be running
            VolumeRow {
                name: "cd".repeat(32),
                size: 100,
                created: NOW - 3 * 3600,
                used_by: vec![],
            },
            // a container holds it
            VolumeRow {
                name: "ef".repeat(32),
                size: 100,
                created: NOW - 5 * DAY,
                used_by: vec![],
            },
            // named, on the owner's list: only a full pass, and then only with an approval
            VolumeRow {
                name: "lane7_db-data".into(),
                size: 100,
                created: NOW - 30 * DAY,
                used_by: vec![],
            },
        ];
        s.containers = vec![ContainerRef {
            id: "c".into(),
            name: "ci-db".into(),
            image_id: "sha256:zz".into(),
            image_name: "x".into(),
            volumes: vec!["ef".repeat(32)],
        }];
    });
    // off (the default): a safe pass takes no volume
    let off = ran(run_pass(
        &pool,
        &f,
        &Policy::default(),
        &opts(true, Scope::Safe),
        None,
    )
    .await
    .unwrap())
    .await;
    assert_eq!(off.planned, 0);
    assert!(f.calls().is_empty());
    // on: the one leftover goes, and the rest stays
    let pol = Policy {
        leftover_volume_hours: 24,
        volume_patterns: vec!["*_db-data".into()],
        ..Policy::default()
    };
    let r = ran(run_pass(&pool, &f, &pol, &opts(true, Scope::Safe), None)
        .await
        .unwrap())
    .await;
    assert_eq!((r.planned, r.deleted), (1, 1));
    assert_eq!(f.calls(), vec![format!("volume rm {anon}")]);
    assert_eq!(f.with(|s| s.volumes.len()), 3);
    let reason: String = sqlx::query_scalar("SELECT reason FROM gc_items WHERE run_id = $1")
        .bind(r.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        reason.contains("a leftover older than 24 hours"),
        "{reason}"
    );
    // the next hour has nothing to do, and the report says what is held
    let again = ran(run_pass(&pool, &f, &pol, &opts(true, Scope::Safe), None)
        .await
        .unwrap())
    .await;
    assert_eq!(again.planned, 0);
    assert_eq!(f.calls().len(), 1);
    let report: serde_json::Value = sqlx::query_scalar("SELECT report FROM gc_runs WHERE id = $1")
        .bind(again.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(report["volumes_young"]["count"], 1);
    assert_eq!(report["volumes_in_use"]["count"], 1);
}

#[tokio::test]
async fn a_docker_that_cannot_be_read_ends_the_pass_as_failed_without_deleting() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    // a client whose every call fails
    #[derive(Clone)]
    struct Broken;
    impl DockerApi for Broken {
        async fn list_images(
            &self,
        ) -> Result<Vec<ImageRow>, tasklane_orchestrator::gc::DockerError> {
            Err(tasklane_orchestrator::gc::DockerError(
                "cannot connect to the Docker daemon".into(),
            ))
        }
        async fn list_volumes(
            &self,
        ) -> Result<Vec<VolumeRow>, tasklane_orchestrator::gc::DockerError> {
            Ok(vec![])
        }
        async fn build_cache(
            &self,
        ) -> Result<tasklane_orchestrator::gc::BuildCache, tasklane_orchestrator::gc::DockerError>
        {
            Ok(Default::default())
        }
        async fn containers(
            &self,
        ) -> Result<Vec<ContainerRef>, tasklane_orchestrator::gc::DockerError> {
            Ok(vec![])
        }
        async fn remove_image(
            &self,
            _: &str,
        ) -> Result<(), tasklane_orchestrator::gc::DockerError> {
            panic!("must not delete")
        }
        async fn remove_volume(
            &self,
            _: &str,
        ) -> Result<(), tasklane_orchestrator::gc::DockerError> {
            panic!("must not delete")
        }
        async fn prune_build_cache(
            &self,
            _: u64,
            _: u64,
        ) -> Result<u64, tasklane_orchestrator::gc::DockerError> {
            panic!("must not delete")
        }
    }
    let r = ran(run_pass(
        &pool,
        &Broken,
        &Policy::default(),
        &opts(true, Scope::All),
        None,
    )
    .await
    .unwrap())
    .await;
    assert_eq!(r.status, "failed");
    let (status, error): (String, Option<String>) =
        sqlx::query_as("SELECT status, error FROM gc_runs WHERE id = $1")
            .bind(r.run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "failed");
    assert!(error.unwrap().contains("Docker daemon"));
}

// ---- through the orchestrator: what TASKLANE_GC and the disk state decide

fn gc_world_cfg(
    mode: GcMode,
    f: &FakeDocker,
) -> impl FnOnce(&mut tasklane_orchestrator::Config) + '_ {
    move |cfg| {
        cfg.gc.mode = mode;
        cfg.gc.docker = tasklane_orchestrator::gc::AnyDocker::Fake(f.clone());
        cfg.gc.pause = Duration::ZERO;
        cfg.gc.first_after = Duration::ZERO;
        cfg.gc.check_every = Duration::from_millis(50);
    }
}

fn old_images(f: &FakeDocker) {
    // real time, so ages are against the real clock: 8 tags between 10 and 17 days old
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    f.with(|s| {
        s.images = (0..8)
            .map(|n| ImageRow {
                id: format!("sha256:a{n}"),
                repo: "app".into(),
                tag: format!("t{n}"),
                size: 10,
                created: now - (10 + n) * DAY,
                in_use: false,
            })
            .collect()
    });
}

#[tokio::test]
async fn with_the_setting_off_a_pass_does_nothing() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let f = FakeDocker::default();
    old_images(&f);
    let w = common::world(pool.clone(), gc_world_cfg(GcMode::Off, &f)).await;
    assert_eq!(
        w.orch
            .gc_pass(None, "manual", "t", false, None)
            .await
            .unwrap(),
        PassOutcome::Off
    );
    assert_eq!(
        common::count(&pool, "SELECT count(*) FROM gc_runs").await,
        0
    );
    assert!(f.calls().is_empty());
}

#[tokio::test]
async fn with_the_setting_dry_a_pass_only_plans() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let f = FakeDocker::default();
    old_images(&f);
    let w = common::world(pool.clone(), gc_world_cfg(GcMode::Dry, &f)).await;
    let r = ran(w
        .orch
        .gc_pass(None, "manual", "t", false, None)
        .await
        .unwrap())
    .await;
    assert_eq!((r.planned, r.deleted), (3, 0));
    assert!(f.calls().is_empty(), "dry mode deletes nothing");
}

#[tokio::test]
async fn with_the_setting_on_only_the_plan_only_button_holds_back() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let f = FakeDocker::default();
    old_images(&f);
    let w = common::world(pool.clone(), gc_world_cfg(GcMode::On, &f)).await;
    // "run now (plan only)" still deletes nothing
    let r = ran(w
        .orch
        .gc_pass(None, "manual", "owner", true, None)
        .await
        .unwrap())
    .await;
    assert_eq!((r.planned, r.deleted), (3, 0));
    assert!(f.calls().is_empty());
    let r = ran(w
        .orch
        .gc_pass(None, "hourly", "gc", false, None)
        .await
        .unwrap())
    .await;
    assert_eq!(r.deleted, 3);
    assert_eq!(f.calls().len(), 3);
}

#[tokio::test]
async fn a_hard_disk_widens_the_pass_to_cache_and_volumes_and_a_soft_one_does_not() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let f = FakeDocker::default();
    f.with(|s| {
        s.build_cache.total = 90_000_000_000;
        s.build_cache.reclaimable = 80_000_000_000;
    });
    let w = common::world(pool.clone(), gc_world_cfg(GcMode::On, &f)).await;
    let live = w.orch.config().gc.live.clone();
    let marks = w.orch.config().gc.marks;
    live.observe(marks.soft - 1, &marks);
    let r = ran(w
        .orch
        .gc_pass(None, "watermark", "gc", false, None)
        .await
        .unwrap())
    .await;
    assert_eq!(r.planned, 0, "soft: images only");
    live.observe(marks.hard - 1, &marks);
    let r = ran(w
        .orch
        .gc_pass(None, "watermark", "gc", false, None)
        .await
        .unwrap())
    .await;
    assert_eq!((r.planned, r.deleted), (1, 1));
    assert_eq!(f.calls(), vec!["prune 168h keep 30000000000"]);
    let state: String = sqlx::query_scalar("SELECT state FROM gc_runs WHERE id = $1")
        .bind(r.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "hard");
}

#[tokio::test]
async fn the_daemon_loop_runs_a_pass_and_stops_when_told() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let f = FakeDocker::default();
    old_images(&f);
    let w = common::world(pool.clone(), gc_world_cfg(GcMode::On, &f)).await;
    let orch = std::sync::Arc::new(w.orch);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = orch.spawn_gc(stop_rx);
    let mut seen = 0;
    for _ in 0..100 {
        seen = common::count(&pool, "SELECT count(*) FROM gc_runs WHERE status = 'done'").await;
        if seen > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        seen, 1,
        "one pass at start (the hourly one is not due again)"
    );
    assert_eq!(f.calls().len(), 3);
    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the loop stops")
        .unwrap();
}
