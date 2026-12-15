//! Production reconciliation safety: replacing the database file stops
//! destructive cleanup of files the old database owns.

use std::{
    collections::BTreeMap,
    fs,
    time::{Duration, SystemTime},
};

use sqlx::Connection as _;
use viz_server::test_util::Sim;

fn age(path: &std::path::Path) {
    let old = SystemTime::now() - Duration::from_hours(2);
    fs::File::open(path)
        .and_then(|file| file.set_modified(old))
        .expect("age a path");
}

#[tokio::test]
async fn replacing_the_database_stops_destructive_cleanup() {
    let root = tempfile::tempdir().expect("temp dir");
    let sim = Sim::open(root.path(), BTreeMap::new()).await;

    let payload = b"old database blob".to_vec();
    let info = sim
        .put_blob(
            "old.bin".to_owned(),
            "application/octet-stream".to_owned(),
            payload,
        )
        .await
        .expect("put blob");
    let blob_path = sim.blob_path(&info.reference.blob);
    age(&blob_path);
    let state = sim
        .database_path()
        .parent()
        .expect("the database has a parent")
        .to_path_buf();
    let attachment = state.join("attachments/orphan-thread");
    let scratch = sim.scratch().join("orphan-scratch");
    for dir in [&attachment, &scratch] {
        fs::create_dir_all(dir).expect("make managed directory");
        age(dir);
    }

    let url = format!("sqlite://{}", sim.database_path().display());
    let mut db = sqlx::SqliteConnection::connect(&url)
        .await
        .expect("connect to the state database");
    sqlx::query("UPDATE blobs SET created_at = 1")
        .execute(&mut db)
        .await
        .expect("age blob rows");
    drop(db);

    let database = sim.database_path().to_path_buf();
    let moved = root.path().join("viz.sqlite.old");
    fs::rename(&database, &moved).expect("move the opened database aside");
    fs::write(&database, b"replacement database").expect("write a replacement inode");

    sim.reconcile().await;

    assert!(
        blob_path.exists(),
        "an aged blob was swept despite the database identity mismatch"
    );
    assert!(
        attachment.exists(),
        "an orphaned attachment directory was swept despite the database identity mismatch"
    );
    assert!(
        scratch.exists(),
        "a stale scratch directory was swept despite the database identity mismatch"
    );
    sim.shutdown().await;
}
