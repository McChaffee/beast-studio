//! Recovery copies end to end: a session is edited, the "app" ends badly or well, and the
//! next start looks at what is there.

use crate::autosave::*;
use crate::{AudioMode, Studio, StudioConfig};
use ph_commands::{Caller, Request};
use ph_core::Project;
use ph_engine::EngineConfig;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

fn studio(dir: &Path, project: Project) -> Studio {
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets");
    Studio::start(
        StudioConfig {
            project_dir: dir.to_path_buf(),
            assets_dir: assets,
            library_roots: vec![],
            exports_dir: None,
            projects_dir: None,
            engine: EngineConfig::default(),
            audio: AudioMode::Silent,
            plugins: Default::default(),
        },
        project,
    )
    .unwrap()
}

fn run(s: &Studio, command: &str, params: Value) {
    let mut r = Request::new(command, params);
    r.confirm = true;
    s.session.execute(&Caller::human(), r).unwrap();
}

fn tempo(s: &Studio, bpm: f64) {
    run(s, "project.set_tempo", json!({ "bpm": bpm }));
}

/// Copies only when asked, so tests do not wait.
fn saver(s: &Studio, recovery: &Path) -> Autosaver {
    Autosaver::start(
        s.session.clone(),
        recovery.into(),
        Duration::from_secs(3600),
    )
    .unwrap()
}

fn settle(done: impl Fn() -> bool) -> bool {
    (0..200).any(|_| {
        std::thread::sleep(Duration::from_millis(20));
        done()
    })
}

/// Ends a run as a crash does: the files stay and the lock goes.
fn crash(a: Autosaver, recovery: &Path, runs: usize) {
    drop(a);
    assert!(settle(|| recoverable(recovery).len() == runs));
}

fn bpm(r: &Recoverable) -> f64 {
    r.project.settings.bpm
}

#[test]
fn a_crash_leaves_the_unsaved_song_and_the_save_untouched() {
    let (tmp, rec) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (song, rec) = (tmp.path().join("song"), rec.path());
    let s = studio(&song, Project::empty("Song"));
    run(&s, "file.save", json!({}));
    let on_disk = std::fs::read(song.join("project.json")).unwrap();
    let a = saver(&s, rec);
    assert!(!a.copy_now(), "everything is saved");
    tempo(&s, 99.0);
    assert!(a.copy_now());
    assert!(!a.copy_now(), "nothing new");
    assert!(recoverable(rec).is_empty(), "this run is still going");
    assert_eq!(std::fs::read(song.join("project.json")).unwrap(), on_disk);
    crash(a, rec, 1);

    // the next start: the song comes back unsaved, and saving goes to its own folder
    let other = tmp.path().join("other");
    let s = studio(&other, Project::empty("Untitled"));
    let a = saver(&s, rec);
    let r = recoverable(rec).remove(0);
    assert_eq!((bpm(&r), r.apart), (99.0, false));
    let old = r.run.clone();
    a.restore(r);
    assert!(settle(|| !old.exists()), "replaced by a copy of this run");
    assert_eq!(s.session.project().unwrap().settings.bpm, 99.0);
    assert!(s.session.call(|s, _| s.unsaved()).unwrap());
    run(&s, "file.save", json!({}));
    let saved = ph_formats::load_project(&song).unwrap();
    assert_eq!(saved.settings.bpm, 99.0);
    assert!(!other.join("project.json").exists());
    a.finish();
    assert_eq!(std::fs::read_dir(rec).unwrap().count(), 0);
}

/// The overwrite bug of 2026-12-30 must not come back through a recovery: a new song started
/// in the folder of a saved one is restored as another song.
#[test]
fn a_restored_new_song_is_not_saved_over_the_old_one() {
    let (tmp, rec) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (song, rec) = (tmp.path().join("song"), rec.path());
    let s = studio(&song, Project::empty("Song"));
    run(&s, "file.save", json!({}));
    run(&s, "project.new", json!({}));
    let a = saver(&s, rec);
    assert!(!a.copy_now(), "a new song nobody touched");
    tempo(&s, 77.0);
    assert!(a.copy_now());
    crash(a, rec, 1);

    let s = studio(&tmp.path().join("other"), Project::empty("Untitled"));
    let a = saver(&s, rec);
    let r = recoverable(rec).remove(0);
    assert!(r.apart);
    let old = r.run.clone();
    a.restore(r);
    assert!(settle(|| !old.exists()));
    let save = s
        .session
        .execute(&Caller::human(), Request::new("file.save", json!({})));
    assert!(matches!(save, Err(ph_commands::CmdError::OtherProject(_))));
    assert_eq!(
        ph_formats::load_project(&song).unwrap().settings.title,
        "Song"
    );

    // still another song when this run crashes too
    crash(a, rec, 1);
    assert!(recoverable(rec)[0].apart);
}

#[test]
fn nothing_is_offered_after_a_save_or_a_clean_exit() {
    let (tmp, rec) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let rec = rec.path();
    let s = studio(tmp.path(), Project::empty("Song"));
    // saved after the copy, then a crash
    let a = saver(&s, rec);
    tempo(&s, 90.0);
    assert!(a.copy_now());
    run(&s, "file.save", json!({}));
    assert!(!a.copy_now());
    drop(a);
    assert!(settle(|| {
        assert!(recoverable(rec).is_empty());
        std::fs::read_dir(rec).unwrap().count() == 0
    }));
    // quit with "Don't save"
    let a = saver(&s, rec);
    tempo(&s, 91.0);
    assert!(a.copy_now());
    a.finish();
    assert_eq!(std::fs::read_dir(rec).unwrap().count(), 0);
}

#[test]
fn ten_copies_are_kept_and_a_damaged_one_is_passed_over() {
    let (tmp, rec) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let rec = rec.path();
    let s = studio(tmp.path(), Project::empty("Song"));
    let a = saver(&s, rec);
    for i in 0..KEEP + 3 {
        tempo(&s, 100.0 + i as f64);
        assert!(a.copy_now());
    }
    let run = std::fs::read_dir(rec)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut files: Vec<_> = std::fs::read_dir(&run)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    assert_eq!(files.len(), KEEP);
    crash(a, rec, 1);
    assert_eq!(bpm(&recoverable(rec)[0]), 112.0);
    std::fs::write(files.last().unwrap(), "{ \"at\": 1").unwrap();
    let r = recoverable(rec).remove(0);
    assert_eq!(bpm(&r), 111.0);
    discard(&r);
    assert!(!run.exists());
}

/// Saved again after the copy (by another run, say): restoring must not lead to a save over
/// the newer one. And a copy that cannot be written is reported.
#[test]
fn a_newer_save_is_kept_and_problems_are_told() {
    let (tmp, rec) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let s = studio(tmp.path(), Project::empty("Song"));
    run(&s, "file.save", json!({}));
    let a = saver(&s, rec.path());
    tempo(&s, 90.0);
    assert!(a.copy_now());
    crash(a, rec.path(), 1);
    let later = std::time::SystemTime::now() + Duration::from_secs(60);
    std::fs::File::options()
        .write(true)
        .open(tmp.path().join("project.json"))
        .unwrap()
        .set_modified(later)
        .unwrap();
    assert!(recoverable(rec.path())[0].apart);

    let blocked = tmp.path().join("a-file");
    std::fs::write(&blocked, "").unwrap();
    let a = saver(&s, &blocked);
    assert!(!a.copy_now());
    assert!(a.problem().is_some());
}
