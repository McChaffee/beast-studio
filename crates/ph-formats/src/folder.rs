//! The project folder: `project.json` plus `samples/`, `renders/` and `history/`.

use crate::{FormatError, FormatResult};
use ph_core::{ClipKind, FORMAT_VERSION, MIXER_INSERTS, PLAYLIST_TRACKS, Project};
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const PROJECT_FILE: &str = "project.json";
pub const SAMPLES_DIR: &str = "samples";
pub const RENDERS_DIR: &str = "renders";
pub const HISTORY_DIR: &str = "history";
pub const HISTORY_LOG: &str = "history/log.jsonl";

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> FormatError + '_ {
    move |source| FormatError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// The exact text `project.json` holds for `project`: pretty-printed, trailing newline.
/// Key order follows the model's struct field order and its sorted maps, so the same project
/// always produces the same bytes.
pub fn project_to_json(project: &Project) -> String {
    let mut s = serde_json::to_string_pretty(project).expect("project always serializes");
    s.push('\n');
    s
}

/// Saves `project` into the folder `dir` (created if missing), along with empty `samples/`,
/// `renders/` and `history/` folders. `project.json` is written to a temporary file and
/// renamed, so a crash never leaves half a project. Saving twice is byte-identical. A
/// project of another format version that this replaces is kept beside it first (see
/// [`backup_other_version`]), since the older build that wrote it cannot read the new file.
pub fn save_project(project: &Project, dir: &Path) -> FormatResult<()> {
    for sub in [SAMPLES_DIR, RENDERS_DIR, HISTORY_DIR] {
        let p = dir.join(sub);
        fs::create_dir_all(&p).map_err(io(&p))?;
    }
    let target = dir.join(PROJECT_FILE);
    backup_other_version(dir)?;
    replace_file(&target, project_to_json(project).as_bytes())
}

/// Writes `bytes` to a temporary file beside `target`, flushes it to the disk, and renames
/// it into place: after a crash or a power cut `target` is the old file or the new one.
fn replace_file(target: &Path, bytes: &[u8]) -> FormatResult<()> {
    let mut tmp = target.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut f = fs::File::create(&tmp).map_err(io(&tmp))?;
    f.write_all(bytes).map_err(io(&tmp))?;
    f.sync_all().map_err(io(&tmp))?;
    drop(f);
    fs::rename(&tmp, target).map_err(io(target))
}

/// Keeps the `project.json` in `dir` as `project.v<version>.json` (then `project.v<version>-2.json`,
/// ...) when it is not of this build's format version. Never replaces a file; an identical
/// copy already there is enough. Returns the copy, if one was needed.
fn backup_other_version(dir: &Path) -> FormatResult<Option<PathBuf>> {
    #[derive(serde::Deserialize)]
    struct Version {
        format_version: u64,
    }
    let file = dir.join(PROJECT_FILE);
    let bytes = match fs::read(&file) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io(&file)(e)),
    };
    let v = match serde_json::from_slice::<Version>(&bytes) {
        Ok(v) if v.format_version != FORMAT_VERSION as u64 => v.format_version,
        _ => return Ok(None),
    };
    for n in 1.. {
        let copy = dir.join(match n {
            1 => format!("project.v{v}.json"),
            n => format!("project.v{v}-{n}.json"),
        });
        match fs::read(&copy) {
            Ok(b) if b == bytes => return Ok(Some(copy)),
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                replace_file(&copy, &bytes)?;
                return Ok(Some(copy));
            }
            Err(e) => return Err(io(&copy)(e)),
        }
    }
    unreachable!("the loop ends at the first free name")
}

/// Loads a project folder, migrating older versions to the current one and checking the
/// result is consistent.
pub fn load_project(dir: &Path) -> FormatResult<Project> {
    let file = dir.join(PROJECT_FILE);
    let text = fs::read_to_string(&file).map_err(io(&file))?;
    project_from_json(&text)
}

/// Parses the text of a `project.json`, migrating and validating it.
pub fn project_from_json(text: &str) -> FormatResult<Project> {
    let mut value: Value =
        serde_json::from_str(text).map_err(|e| FormatError::Json(e.to_string()))?;
    migrate(&mut value)?;
    let project: Project =
        serde_json::from_value(value).map_err(|e| FormatError::Json(e.to_string()))?;
    validate(&project)?;
    Ok(project)
}

/// Writes the optional persisted patch log (`history/log.jsonl`, one JSON value per line).
/// `ph-formats` does not know the history entry type, so callers pass serialized entries.
pub fn write_history_log(dir: &Path, entries: &[Value]) -> FormatResult<()> {
    let p = dir.join(HISTORY_DIR);
    fs::create_dir_all(&p).map_err(io(&p))?;
    let mut text = String::new();
    for e in entries {
        text.push_str(&serde_json::to_string(e).expect("value serializes"));
        text.push('\n');
    }
    let file = dir.join(HISTORY_LOG);
    fs::write(&file, text).map_err(io(&file))
}

/// Reads the persisted patch log, if there is one.
pub fn read_history_log(dir: &Path) -> FormatResult<Vec<Value>> {
    let file = dir.join(HISTORY_LOG);
    if !file.exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(&file).map_err(io(&file))?;
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).map_err(|e| FormatError::Json(e.to_string())))
        .collect()
}

/// One migration step: upgrades the JSON of version `n` to version `n + 1` in place.
type Migration = fn(&mut Value) -> FormatResult<()>;

/// `MIGRATIONS[n - 1]` upgrades version `n` to `n + 1`. Add a step here and bump
/// `FORMAT_VERSION` together, and add a fixture of the old version to the tests
/// (`tests/fixtures/`).
const MIGRATIONS: &[Migration] = &[v1_to_v2, v2_to_v3];

/// 1 → 2 (M2): audio and automation clips, the sample registry (`samples`), automation
/// points and the `sample`/`point` id counters were added, all with serde defaults, and a
/// clip without `kind` is a pattern clip. So a version 1 file is already a valid version 2
/// file: nothing to rewrite. Checked, so a damaged file fails here with a clear message.
fn v1_to_v2(value: &mut Value) -> FormatResult<()> {
    let clips = value.get("clips").and_then(Value::as_object);
    if let Some(c) = clips
        .into_iter()
        .flat_map(|m| m.values())
        .find(|c| c.get("kind").is_some())
    {
        return Err(FormatError::Invalid(format!(
            "a version 1 project cannot hold {} clips",
            c["kind"]
        )));
    }
    if value.get("samples").is_some() {
        return Err(FormatError::Invalid(
            "a version 1 project cannot have a sample registry".into(),
        ));
    }
    Ok(())
}

/// 2 → 3 (M3): Beast Sampler instruments (`instruments`), the `instrument`/`group`/`zone` id
/// counters and `MultiSampler.instrument` were added, all with serde defaults, so a version 2
/// file is already a valid version 3 file. Checked: a version 2 file cannot hold instruments.
fn v2_to_v3(value: &mut Value) -> FormatResult<()> {
    if value.get("instruments").is_some() {
        return Err(FormatError::Invalid(
            "a version 2 project cannot hold Beast Sampler instruments".into(),
        ));
    }
    let ids = value.get("next_ids").and_then(Value::as_object);
    if let Some(k) = ["instrument", "group", "zone"]
        .into_iter()
        .find(|k| ids.is_some_and(|m| m.contains_key(*k)))
    {
        return Err(FormatError::Invalid(format!(
            "a version 2 project cannot count {k} ids"
        )));
    }
    Ok(())
}

/// Upgrades `value` (a parsed `project.json`) to [`FORMAT_VERSION`].
pub fn migrate(value: &mut Value) -> FormatResult<()> {
    let found = value
        .get("format_version")
        .and_then(Value::as_u64)
        .ok_or_else(|| FormatError::Json("missing format_version".into()))?;
    if found == 0 {
        return Err(FormatError::BadVersion(found));
    }
    if found > FORMAT_VERSION as u64 {
        return Err(FormatError::TooNew {
            found,
            supported: FORMAT_VERSION,
        });
    }
    for v in found..FORMAT_VERSION as u64 {
        let step = MIGRATIONS
            .get(v as usize - 1)
            .ok_or(FormatError::BadVersion(v))?;
        step(value)?;
        value["format_version"] = Value::from(v + 1);
    }
    Ok(())
}

/// Structural checks a hand-edited or damaged file could break.
pub fn validate(p: &Project) -> FormatResult<()> {
    let bad = |m: String| Err(FormatError::Invalid(m));
    if p.mixer.len() != MIXER_INSERTS + 1 {
        return bad(format!("mixer has {} inserts", p.mixer.len()));
    }
    if p.tracks.len() != PLAYLIST_TRACKS {
        return bad(format!("playlist has {} tracks", p.tracks.len()));
    }
    for id in p.channel_order.iter() {
        if !p.channels.contains_key(id) {
            return bad(format!("channel_order lists missing channel {id}"));
        }
    }
    for id in p.pattern_order.iter() {
        if !p.patterns.contains_key(id) {
            return bad(format!("pattern_order lists missing pattern {id}"));
        }
    }
    for (id, ch) in p.channels.iter() {
        if ch.id != *id
            || ch.insert.0 as usize > MIXER_INSERTS
            || ch
                .outputs
                .iter()
                .any(|(p, to)| *p >= ph_core::MAX_OUTPUT_BUSES || to.0 as usize > MIXER_INSERTS)
        {
            return bad(format!("channel {id} is malformed"));
        }
    }
    for pat in p.patterns.values() {
        for (cid, notes) in &pat.notes {
            if !p.channels.contains_key(cid) {
                return bad(format!(
                    "pattern {} has notes for missing channel {cid}",
                    pat.id
                ));
            }
            for n in notes.values() {
                ph_core::validate_note(n)?;
            }
        }
        for (cid, points) in &pat.cc {
            if !p.channels.contains_key(cid) {
                return bad(format!(
                    "pattern {} has controller points for missing channel {cid}",
                    pat.id
                ));
            }
            for (id, pt) in points {
                if pt.id != *id {
                    return bad(format!("controller point {id} is malformed"));
                }
                ph_core::validate_cc_point(pt)?;
            }
        }
    }
    let mut paths = std::collections::BTreeSet::new();
    for (id, e) in p.samples.iter() {
        if e.id != *id || !paths.insert(e.path.as_str()) {
            return bad(format!("sample {id} is malformed or registered twice"));
        }
    }
    for (id, c) in p.clips.iter() {
        let source_ok = match &c.kind {
            ClipKind::Pattern { pattern } => p.patterns.contains_key(pattern),
            ClipKind::Audio(a) => {
                a.validate()?;
                p.samples.contains_key(&a.sample) && c.offset == 0
            }
            ClipKind::Automation(a) => a.points.iter().all(|(k, pt)| pt.id == *k),
        };
        if c.id != *id || !source_ok || c.track as usize >= p.tracks.len() || c.length == 0 {
            return bad(format!("clip {} points outside the project", c.id));
        }
    }
    validate_instruments(p)
}

/// The Beast Sampler invariants of `ph_core::set`, for a loaded file.
fn validate_instruments(p: &Project) -> FormatResult<()> {
    let bad = |m: String| Err(FormatError::Invalid(m));
    let mut groups = std::collections::BTreeSet::new();
    let mut zones = std::collections::BTreeSet::new();
    for (id, inst) in p.instruments.iter() {
        if inst.id != *id {
            return bad(format!("instrument {id} is malformed"));
        }
        ph_core::validate_instrument_header(inst)?;
        for (gid, g) in &inst.groups {
            if g.id != *gid || !groups.insert(*gid) {
                return bad(format!("group {gid} is malformed or used twice"));
            }
            ph_core::validate_group(g)?;
            if g.articulations
                .iter()
                .any(|a| inst.articulation(*a).is_none())
            {
                return bad(format!("group {gid} plays a missing articulation"));
            }
        }
        for (zid, z) in &inst.zones {
            if z.id != *zid || !zones.insert(*zid) {
                return bad(format!("zone {zid} is malformed or used twice"));
            }
            ph_core::validate_zone(z)?;
            if !inst.groups.contains_key(&z.group) {
                return bad(format!("zone {zid} is in missing group {}", z.group));
            }
            if let ph_core::SampleRef::Registry(s) = z.sample
                && !p.samples.contains_key(&s)
            {
                return bad(format!("zone {zid} plays missing sample {s}"));
            }
        }
        if inst
            .modulation
            .iter()
            .any(|r| r.group.is_some_and(|g| !inst.groups.contains_key(&g)))
        {
            return bad(format!(
                "instrument {id} routes modulation to a missing group"
            ));
        }
    }
    for ch in p.channels.values() {
        if let ph_core::InstrumentSpec::MultiSampler {
            instrument: Some(i),
            ..
        } = &ch.instrument
            && !p.instruments.contains_key(i)
        {
            return bad(format!("channel {} plays missing instrument {i}", ch.id));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ph_core::*;

    fn sample() -> Project {
        let mut ed = Edit::new(&Project::empty("Folder test"));
        let pat = ed.add_pattern("Beat").unwrap();
        let kick = ed
            .add_channel(
                "Kick",
                InstrumentSpec::Sampler {
                    slices: Vec::new(),
                    sample: Some("factory:kick".into()),
                    root_key: 60,
                    params: Default::default(),
                },
            )
            .unwrap();
        let synth = ed
            .add_channel(
                "Bass",
                InstrumentSpec::Synth {
                    preset: None,
                    params: [("cutoff".to_string(), 0.4)].into(),
                },
            )
            .unwrap();
        for i in 0..4 {
            ed.add_note(pat, kick, NoteSpec::new(36, i * PPQ, STEP))
                .unwrap();
        }
        ed.add_note(pat, synth, NoteSpec::new(33, 0, PPQ)).unwrap();
        ed.add_clip(0, pat, 0).unwrap();
        ed.update_insert(InsertId(1), |i| {
            i.effects.push(EffectSlot {
                effect: EffectSpec::Builtin {
                    name: "reverb".into(),
                    params: Default::default(),
                },
                bypass: false,
                mix: 0.3,
            })
        })
        .unwrap();
        ed.finish().0
    }

    #[test]
    fn round_trips_and_is_byte_stable() {
        let dir = tempfile::tempdir().unwrap();
        let p = sample();
        save_project(&p, dir.path()).unwrap();
        let first = fs::read(dir.path().join(PROJECT_FILE)).unwrap();
        for sub in [SAMPLES_DIR, RENDERS_DIR, HISTORY_DIR] {
            assert!(dir.path().join(sub).is_dir());
        }
        let loaded = load_project(dir.path()).unwrap();
        assert_eq!(loaded, p);
        save_project(&loaded, dir.path()).unwrap();
        assert_eq!(fs::read(dir.path().join(PROJECT_FILE)).unwrap(), first);
        assert!(!dir.path().join("project.json.tmp").exists());
    }

    /// The first save over an older project keeps the original, byte for byte; later saves
    /// add nothing, and a second old file gets a name of its own.
    #[test]
    fn a_project_of_another_version_is_kept_before_it_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let at = |n: &str| dir.path().join(n);
        let copies = || {
            fs::read_dir(dir.path())
                .unwrap()
                .filter(|e| {
                    let n = e.as_ref().unwrap().file_name();
                    n.to_string_lossy().starts_with("project.")
                })
                .count()
        };
        let old = project_to_json(&sample()).replacen(
            &format!("\"format_version\": {FORMAT_VERSION}"),
            "\"format_version\": 2",
            1,
        );
        fs::write(at(PROJECT_FILE), &old).unwrap();
        let p = load_project(dir.path()).unwrap();
        assert_eq!(copies(), 1, "opening writes nothing");
        save_project(&p, dir.path()).unwrap();
        assert_eq!(fs::read_to_string(at("project.v2.json")).unwrap(), old);
        assert_eq!(load_project(dir.path()).unwrap(), p);
        save_project(&p, dir.path()).unwrap();
        assert_eq!(copies(), 2);

        // the same old file put back: the copy is already there
        fs::write(at(PROJECT_FILE), &old).unwrap();
        save_project(&p, dir.path()).unwrap();
        assert_eq!(copies(), 2);

        let other = format!("{old}\n");
        fs::write(at(PROJECT_FILE), &other).unwrap();
        save_project(&p, dir.path()).unwrap();
        assert_eq!(fs::read_to_string(at("project.v2.json")).unwrap(), old);
        assert_eq!(fs::read_to_string(at("project.v2-2.json")).unwrap(), other);
        assert_eq!(copies(), 3);
    }

    /// When the copy cannot be made, the old project is not replaced.
    #[test]
    fn no_copy_no_save() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(PROJECT_FILE);
        fs::write(&file, "{ \"format_version\": 2 }").unwrap();
        fs::create_dir(dir.path().join("project.v2.json")).unwrap();
        assert!(save_project(&sample(), dir.path()).is_err());
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "{ \"format_version\": 2 }"
        );
    }

    #[test]
    fn json_is_readable() {
        let text = project_to_json(&sample());
        assert!(text.contains("\n  \"settings\""));
        assert!(text.contains("\"volume\": 0.78"), "f32 values print short");
        assert!(text.ends_with("}\n"));
    }

    #[test]
    fn newer_version_is_refused() {
        let mut v = serde_json::to_value(sample()).unwrap();
        v["format_version"] = Value::from(FORMAT_VERSION + 1);
        let err = project_from_json(&v.to_string()).unwrap_err();
        assert!(matches!(err, FormatError::TooNew { .. }), "{err}");
    }

    #[test]
    fn missing_or_zero_version_is_refused() {
        assert!(project_from_json("{}").is_err());
        let mut v = serde_json::to_value(sample()).unwrap();
        v["format_version"] = Value::from(0);
        assert!(matches!(
            project_from_json(&v.to_string()),
            Err(FormatError::BadVersion(0))
        ));
    }

    #[test]
    fn inconsistent_projects_are_refused() {
        let mut v = serde_json::to_value(sample()).unwrap();
        v["channel_order"] = serde_json::json!([0, 99]);
        assert!(matches!(
            project_from_json(&v.to_string()),
            Err(FormatError::Invalid(_))
        ));
    }

    #[test]
    fn history_log_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let entries = vec![serde_json::json!({"txn": 1}), serde_json::json!({"txn": 2})];
        write_history_log(dir.path(), &entries).unwrap();
        assert_eq!(read_history_log(dir.path()).unwrap(), entries);
        let empty = tempfile::tempdir().unwrap();
        assert!(read_history_log(empty.path()).unwrap().is_empty());
    }

    #[test]
    fn missing_folder_reports_the_path() {
        let err = load_project(Path::new("definitely/not/here")).unwrap_err();
        assert!(err.to_string().contains("project.json"), "{err}");
    }
}
