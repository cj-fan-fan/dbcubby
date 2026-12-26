//! 「用示例库试一试」 (1.15.0): the sample connection is reused; when its file was deleted, a
//! new copy is built for that same connection — no second, broken entry.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use db_client_lib::commands::novice::sample_in;
use db_client_lib::drivers::DbKind;
use db_client_lib::notes::Notes;
use db_client_lib::novice::display::Displays;
use db_client_lib::novice::{Novice, NoviceFile};
use db_client_lib::store::config::{ConfigStore, Environment};

#[tokio::test]
async fn deleted_sample_file_is_rebuilt_for_the_same_connection() {
    let dir = std::env::temp_dir().join(format!("n115-sample-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = ConfigStore::load(&dir).unwrap();
    let novice = Novice::new(&dir, NoviceFile::default());
    let notes = Notes::new(&dir);
    let displays = Displays::new(&dir);

    let first = sample_in(&store, &dir, &novice, &notes, &displays).await.unwrap();
    assert_eq!((first.kind, first.environment), (DbKind::Sqlite, Environment::Dev));
    let path = std::path::PathBuf::from(first.file_path.clone().unwrap());
    assert!(path.is_file());
    assert_eq!(novice.get().sample_conn.as_deref(), Some(first.id.as_str()));
    // Names and plain values are on for the sample whatever the mode (full mode's default is off).
    assert_eq!(novice.get().fk_labels.get(&first.id), Some(&true));
    assert_eq!(novice.get().plain_values.get(&first.id), Some(&true));

    // Clicked again while the file is there: the same connection, nothing new.
    let again = sample_in(&store, &dir, &novice, &notes, &displays).await.unwrap();
    assert_eq!(again.id, first.id);
    assert_eq!(again.file_path, first.file_path);
    assert_eq!(store.list().await.len(), 1);

    // The file deleted: rebuilt, for the same connection. Its display rules were cleared too
    // as well: rebuilding puts the sample's rules back.
    std::fs::remove_file(&path).unwrap();
    displays.remove_connection(&first.id).unwrap();
    assert!(displays.get(&first.id, db_client_lib::novice::sample::DB).is_empty());
    let rebuilt = sample_in(&store, &dir, &novice, &notes, &displays).await.unwrap();
    assert_eq!(rebuilt.id, first.id, "the same connection");
    assert!(std::path::Path::new(rebuilt.file_path.as_deref().unwrap()).is_file());
    // A different file: a session still open on the deleted one never passes for the new copy
    // (the config changes, and the app reconnects).
    assert_ne!(rebuilt.file_path, first.file_path, "a new file, not the deleted one's name");
    let all = store.list().await;
    assert_eq!(all.len(), 1, "no second entry: {:?}", all.iter().map(|c| &c.name).collect::<Vec<_>>());
    assert_eq!(all[0].file_path, rebuilt.file_path, "the saved connection points at the new file");
    assert_eq!(novice.get().sample_conn.as_deref(), Some(first.id.as_str()));
    // Its display rules are there again.
    assert!(!displays.get(&first.id, db_client_lib::novice::sample::DB).is_empty());

    // The connection deleted by hand: a new one is made.
    store.remove(&first.id).await.unwrap();
    let fresh = sample_in(&store, &dir, &novice, &notes, &displays).await.unwrap();
    assert_ne!(fresh.id, first.id);
    assert_eq!(store.list().await.len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}
