//! Recovery copies: the unsaved song, written every couple of minutes to a folder of the
//! user's own (never into a project folder, never over a save), and offered at the next start
//! when the app ended without closing.
//!
//! ```text
//! <recovery>/
//!   <run>/            one per running app, made with its first copy
//!     lock            held locked while the app runs; the system lets go of it in a crash
//!     000001.json     the copies, newest last, at most [`KEEP`]
//!     saved           there while everything is saved: nothing to recover
//! ```
//!
//! A run whose lock is free, with copies and without `saved`, ended badly: [`recoverable`]
//! lists it. A clean exit removes the run ([`Autosaver::finish`]).
//!
//! A copy holds the project model and where its files are. Audio is already in the project
//! folder when it is imported or recorded, so it is found again. What a hosted plugin changed
//! inside itself since the last save is **not** in a copy (only a save asks plugins for their
//! state), nor are the values a running KSP script keeps to itself.

use ph_commands::{FileAccess, SessionHandle};
use ph_core::Project;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Copies kept per run.
pub const KEEP: usize = 10;
/// How often the app makes a copy when something changed.
pub const EVERY: Duration = Duration::from_secs(120);
/// How soon a save is noticed.
const LOOK: Duration = Duration::from_secs(5);

const LOCK: &str = "lock";
const SAVED: &str = "saved";

/// `recovery` in the user's data folder.
pub fn default_recovery_dir() -> Option<PathBuf> {
    use crate::userdirs::{Era, data_dir_in, process_env};
    data_dir_in(&process_env, Era::Current).map(|d| d.join("recovery"))
}

#[derive(Serialize, Deserialize)]
struct Copy<P> {
    /// Unix seconds.
    at: u64,
    /// The project folder the song's relative paths are in.
    project_dir: PathBuf,
    /// The song is not the project saved in that folder.
    apart: bool,
    project: P,
}

/// The newest readable copy of a run that ended without closing.
#[derive(Clone, Debug)]
pub struct Recoverable {
    /// The run's folder.
    pub run: PathBuf,
    /// When the copy was made (Unix seconds).
    pub at: u64,
    pub project_dir: PathBuf,
    /// Saving must not replace the project in `project_dir`: it is another song, or it was
    /// saved again after this copy.
    pub apart: bool,
    pub project: Arc<Project>,
}

fn unix_now() -> u64 {
    unix(SystemTime::now())
}

fn unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The copies in a run, oldest first.
fn copies(run: &Path) -> Vec<(u64, PathBuf)> {
    let mut out: Vec<(u64, PathBuf)> = fs::read_dir(run)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            Some((name.strip_suffix(".json")?.parse().ok()?, e.path()))
        })
        .collect();
    out.sort();
    out
}

fn read_copy(path: &Path) -> Option<Copy<Project>> {
    let c: Copy<serde_json::Value> = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    Some(Copy {
        at: c.at,
        project_dir: c.project_dir,
        apart: c.apart,
        // migrated and checked like any project file
        project: ph_formats::project_from_json(&c.project.to_string()).ok()?,
    })
}

/// Whether the app that made this run is gone.
fn ended(run: &Path) -> bool {
    File::open(run.join(LOCK)).is_ok_and(|f| f.try_lock().is_ok())
}

/// Removes a run: only the files this module makes, then the folder if nothing else is in it.
fn remove_run(run: &Path) {
    for (_, p) in copies(run) {
        let _ = fs::remove_file(p);
    }
    for f in [SAVED, LOCK] {
        let _ = fs::remove_file(run.join(f));
    }
    let _ = fs::remove_dir(run);
}

/// What can be recovered, newest first. Runs that ended with everything saved are cleared away.
pub fn recoverable(recovery: &Path) -> Vec<Recoverable> {
    let mut out = Vec::new();
    for e in fs::read_dir(recovery).into_iter().flatten().flatten() {
        let run = e.path();
        if !run.is_dir() || !ended(&run) {
            continue;
        }
        if run.join(SAVED).exists() {
            remove_run(&run);
            continue;
        }
        // a damaged copy (a full disk, a power cut) leaves the one before it
        let Some(c) = copies(&run).iter().rev().find_map(|(_, p)| read_copy(p)) else {
            continue;
        };
        let saved_since = fs::metadata(c.project_dir.join(ph_formats::PROJECT_FILE))
            .and_then(|m| m.modified())
            .is_ok_and(|t| unix(t) > c.at);
        out.push(Recoverable {
            run,
            at: c.at,
            apart: c.apart || saved_since,
            project_dir: c.project_dir,
            project: Arc::new(c.project),
        });
    }
    out.sort_by_key(|r| std::cmp::Reverse(r.at));
    out
}

/// Deletes a run's copies for good.
pub fn discard(r: &Recoverable) {
    if ended(&r.run) {
        remove_run(&r.run);
    }
}

enum Msg {
    CopyNow(Sender<bool>),
    Restore(Box<Recoverable>),
    Finish,
}

/// Makes the recovery copies of one session, on a thread of its own. Dropping it stops the
/// copies and keeps what is there; [`Autosaver::finish`] also removes them.
pub struct Autosaver {
    tx: Sender<Msg>,
    thread: Option<std::thread::JoinHandle<()>>,
    problem: Arc<Mutex<Option<String>>>,
}

impl Autosaver {
    /// Copies `session` into a new run in `recovery` whenever `every` has passed since the last
    /// copy and there is something new and unsaved.
    pub fn start(
        session: SessionHandle,
        recovery: PathBuf,
        every: Duration,
    ) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let problem = Arc::new(Mutex::new(None));
        let mut w = Writer {
            session,
            recovery,
            run: None,
            next: 1,
            last: None,
            problem: problem.clone(),
        };
        let look = LOOK.min(every);
        let thread = std::thread::Builder::new()
            .name("ph-autosave".into())
            .spawn(move || {
                let mut due = Instant::now() + every;
                loop {
                    match rx.recv_timeout(look) {
                        Err(RecvTimeoutError::Timeout) => {
                            let now = Instant::now();
                            if w.look(now >= due) {
                                due = now + every;
                            }
                        }
                        Ok(Msg::CopyNow(reply)) => {
                            let _ = reply.send(w.look(true));
                            due = Instant::now() + every;
                        }
                        Ok(Msg::Restore(r)) => w.restore(*r),
                        Ok(Msg::Finish) => return w.finish(),
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            tx,
            thread: Some(thread),
            problem,
        })
    }

    /// Makes a copy now if there is something new and unsaved; whether one was made.
    pub fn copy_now(&self) -> bool {
        let (tx, rx) = mpsc::channel();
        self.tx.send(Msg::CopyNow(tx)).is_ok() && rx.recv().unwrap_or(false)
    }

    /// Opens a recovered song in the session, as an unsaved one. Its old copies are removed
    /// once this run has a copy of it. Returns at once.
    pub fn restore(&self, r: Recoverable) {
        let _ = self.tx.send(Msg::Restore(Box::new(r)));
    }

    /// Why the last copy could not be made, until one can.
    pub fn problem(&self) -> Option<String> {
        self.problem.lock().ok()?.clone()
    }

    /// The app closes and the person has decided about unsaved changes: no copies needed.
    pub fn finish(mut self) {
        let _ = self.tx.send(Msg::Finish);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Writer {
    session: SessionHandle,
    recovery: PathBuf,
    run: Option<(PathBuf, File)>,
    next: u64,
    /// The snapshot in the newest copy.
    last: Option<Arc<Project>>,
    problem: Arc<Mutex<Option<String>>>,
}

impl Writer {
    /// Notes whether everything is saved, and makes a copy if one is `due` and useful.
    fn look(&mut self, due: bool) -> bool {
        let Ok((project, unsaved, apart, dir)) = self.session.call(|s, h| {
            (
                s.project().clone(),
                s.unsaved(),
                s.detached(),
                h.resolve_path(".", FileAccess::Read),
            )
        }) else {
            return false;
        };
        if !unsaved {
            if let Some((run, _)) = &self.run {
                let _ = File::create(run.join(SAVED));
            }
            self.last = None;
            return false;
        }
        if !due || self.last.as_ref().is_some_and(|l| Arc::ptr_eq(l, &project)) {
            return false;
        }
        let dir = dir.unwrap_or_default();
        let made = self.write(&Copy {
            at: unix_now(),
            project_dir: std::path::absolute(&dir).unwrap_or(dir),
            apart,
            project: &*project,
        });
        if made.is_ok() {
            self.last = Some(project);
        }
        if let Ok(mut p) = self.problem.lock() {
            *p = made.as_ref().err().cloned();
        }
        made.is_ok()
    }

    fn write(&mut self, copy: &Copy<&Project>) -> Result<(), String> {
        let err = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
        if self.run.is_none() {
            let name = format!("{}-{}", unix_now(), std::process::id());
            let run = (1..)
                .map(|n| self.recovery.join(format!("{name}-{n}")))
                .find(|p| !p.exists())
                .expect("a free name");
            fs::create_dir_all(&run).map_err(|e| err(&run, e))?;
            let at = run.join(LOCK);
            let lock = File::create(&at).map_err(|e| err(&at, e))?;
            lock.try_lock()
                .map_err(|e| format!("{}: {e}", at.display()))?;
            self.run = Some((run, lock));
        }
        let (run, _) = self.run.as_ref().expect("made above");
        let file = run.join(format!("{:06}.json", self.next));
        let tmp = run.join("copy.tmp");
        let bytes = serde_json::to_vec(copy).map_err(|e| e.to_string())?;
        let write = || {
            let mut f = File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, &file)
        };
        if let Err(e) = write() {
            let _ = fs::remove_file(&tmp);
            return Err(err(&file, e));
        }
        self.next += 1;
        let _ = fs::remove_file(run.join(SAVED));
        let all = copies(run);
        for (_, old) in &all[..all.len().saturating_sub(KEEP)] {
            let _ = fs::remove_file(old);
        }
        Ok(())
    }

    fn restore(&mut self, r: Recoverable) {
        let (dir, apart, project) = (r.project_dir.clone(), r.apart, (*r.project).clone());
        let done = self.session.call(move |s, h| {
            // the folder first, as `file.open` does: a save after this must go there
            if dir.is_dir() {
                h.set_project_dir(&dir);
                s.restore(project, apart);
            } else {
                // its folder is gone: this session's folder holds something else
                s.restore(project, true);
            }
        });
        self.last = None;
        if done.is_ok() && self.look(true) {
            discard(&r);
        }
    }

    fn finish(self) {
        if let Some((run, lock)) = self.run {
            drop(lock);
            remove_run(&run);
        }
    }
}
