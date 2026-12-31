//! Installed plugins in a project: adding one as a channel's instrument or as a mixer effect,
//! naming the plugins the host found, and keeping each loaded copy's state with the project when
//! it is saved. Loading them, and showing their own editors, is the host's
//! ([`loopcraft_audio::hosted`], the desktop app).

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use loopcraft_audio::hosted::Unkept;
use loopcraft_project::{Channel, EffectSlot, Format, Hosted, MAX_EFFECTS, Plugin, Project};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::commands::{Command, cmd, index, insert_mut, missing};
use crate::{Error, Result, Session};

pub const COMMANDS: &[Command] = &[
    cmd(
        "plugin.addInstalled",
        "Add installed plugin",
        "",
        "",
        "plugin ({format, path, id} of one `plugin.installed` lists, or its place there), insert? (an effect goes on this mixer track; the selected one when omitted)",
        add_installed,
    ),
    cmd(
        "plugin.addFolder",
        "Add plugin folder",
        "",
        "",
        "path (a folder to look through for installed plugins; they are looked for again once it is added)",
        add_folder,
    ),
    cmd("plugin.installed", "Installed plugins", "", "", "", installed),
    cmd("plugin.rescan", "Look for installed plugins", "", "", "", rescan),
    cmd(
        "plugin.folders",
        "Plugin folders",
        "",
        "",
        "add? (a folder to look through for installed plugins, besides the standard ones), remove? (one of them)",
        folders,
    ),
];

/// An installed plugin as the host found it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    pub format: Format,
    pub path: String,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub vendor: String,
    /// An instrument (it plays notes); else an effect.
    pub instrument: bool,
}

impl Found {
    /// What the preferences name it by: its format, file and id.
    pub fn key(&self) -> String {
        format!("{}:{}:{}", self.format.label().to_lowercase(), self.path, self.id)
    }
}

/// How the last look for installed plugins went: under way, and the files it left out, and why.
#[derive(Clone, Debug, Default)]
struct Scan {
    busy: bool,
    looked: bool,
    skipped: Vec<String>,
}

static SCAN: Mutex<Scan> = Mutex::new(Scan { busy: false, looked: false, skipped: Vec::new() });

/// What looks for installed plugins, given the folders of one's own: the host's, which answers
/// later with [`finish_scan`].
type Scanner = Box<dyn Fn(Vec<String>) + Send + Sync>;
static SCANNER: OnceLock<Scanner> = OnceLock::new();

/// Sets what looks for installed plugins, once for the process.
pub fn set_scanner(scanner: Scanner) {
    let _ = SCANNER.set(scanner);
}

/// Looks for installed plugins in the standard folders and `folders`, if this build can.
pub fn start_scan(folders: Vec<String>) -> bool {
    let Some(scanner) = SCANNER.get() else { return false };
    SCAN.lock().unwrap_or_else(PoisonError::into_inner).busy = true;
    scanner(folders);
    true
}

/// The host's answer to a look: what it found, and what it left out and why.
pub fn finish_scan(found: Vec<Found>, skipped: Vec<String>) {
    set_installed(found);
    *SCAN.lock().unwrap_or_else(PoisonError::into_inner) = Scan { busy: false, looked: true, skipped };
}

/// How the last look for installed plugins went, for the interface.
#[derive(Clone, Debug, Default)]
pub struct ScanStatus {
    pub busy: bool,
    pub looked: bool,
    pub skipped: Vec<String>,
}

pub fn scan_status() -> ScanStatus {
    let scan = SCAN.lock().unwrap_or_else(PoisonError::into_inner).clone();
    ScanStatus { busy: scan.busy, looked: scan.looked, skipped: scan.skipped }
}

pub(crate) fn scan_state() -> Value {
    let scan = SCAN.lock().unwrap_or_else(PoisonError::into_inner).clone();
    json!({"busy": scan.busy, "looked": scan.looked, "skipped": scan.skipped, "found": installed_plugins().len()})
}

/// The installed plugins the picker offers: all but the hidden ones, the favourites first, each
/// with its place in [`installed_plugins`] (what `plugin.addInstalled` takes).
pub fn offered() -> Vec<(usize, Found)> {
    let (favorite, hidden) = crate::prefs::with(|p| (p.workspace.favorite_installed.clone(), p.workspace.hidden_installed.clone()));
    let mut list: Vec<(usize, Found)> = installed_plugins().into_iter().enumerate().filter(|(_, f)| !hidden.contains(&f.key())).collect();
    list.sort_by_key(|(_, f)| !favorite.contains(&f.key()));
    list
}

/// Every installed plugin as the plugin manager lists it.
pub(crate) fn described() -> Value {
    let (favorite, hidden) = crate::prefs::with(|p| (p.workspace.favorite_installed.clone(), p.workspace.hidden_installed.clone()));
    let describe = |f: Found| {
        let key = f.key();
        json!({"name": f.name, "vendor": f.vendor, "format": f.format, "path": f.path, "id": f.id, "instrument": f.instrument, "key": key, "favorite": favorite.contains(&key), "hidden": hidden.contains(&key)})
    };
    installed_plugins().into_iter().map(describe).collect()
}

/// Marks the installed plugin at place `n` a favourite or hidden, as `p` says.
pub(crate) fn mark(s: &mut Session, n: &Value, p: &Value) -> Result<Value> {
    let list = installed_plugins();
    let at = n.as_u64().map(|n| n as usize).filter(|n| *n < list.len()).ok_or_else(|| missing("installed plugin", n.as_u64().unwrap_or(0) as usize))?;
    let key = list.get(at).map(Found::key).unwrap_or_default();
    let mut options = s.prefs().workspace;
    for (flag, keys) in [("favorite", &mut options.favorite_installed), ("hidden", &mut options.hidden_installed)] {
        match crate::commands::flag(p, flag)? {
            Some(true) => drop(keys.insert(key.clone())),
            Some(false) => drop(keys.remove(&key)),
            None => {}
        }
    }
    crate::bounce::sub(s, "options.set", &json!({"favorite_installed": options.favorite_installed, "hidden_installed": options.hidden_installed}))?;
    Ok(json!({"installed": at, "key": key, "favorite": options.favorite_installed.contains(&key), "hidden": options.hidden_installed.contains(&key)}))
}

/// Looks again for installed plugins in the configured and standard folders; refused for a confined session.
fn rescan(s: &mut Session, _: &Value) -> Result<Value> {
    // A scan reads every configured plugin folder and the standard ones, none of which a confined
    // request's grants cover: a confined session does not start one.
    if s.read_roots.is_some() {
        return Err(Error::BadParam("a plugin scan reads folders outside the agent's file grants; the user looks for plugins in the app".into()));
    }
    if !start_scan(s.prefs().workspace.plugin_folders) {
        return Err(Error::BadParam("this build of LoopCraft does not look for installed plugins".into()));
    }
    Ok(scan_state())
}

/// Lists the folders plugins are looked for in, and adds (checked as stored) or removes one.
fn folders(s: &mut Session, p: &Value) -> Result<Value> {
    let mut folders = s.prefs().workspace.plugin_folders;
    if let Some(add) = crate::commands::text(p, "add").map(str::trim).filter(|f| !f.is_empty()) {
        // The folder is checked as it will be stored: trimmed, and resolved where a session's grants apply,
        // before anything probes it. A confined session probes only folders its read grants cover.
        let effective = s.check_read(std::path::Path::new(add))?;
        if !effective.is_dir() {
            return Err(Error::BadParam(format!("{add} is no folder")));
        }
        let effective = effective.to_string_lossy().into_owned();
        if !folders.contains(&effective) {
            folders.push(effective);
        }
    }
    if let Some(remove) = crate::commands::text(p, "remove") {
        folders.retain(|f| f != remove);
    }
    crate::bounce::sub(s, "options.set", &json!({"plugin_folders": folders}))?;
    Ok(json!({"folders": s.prefs().workspace.plugin_folders}))
}

/// Adds the folder `path` to the ones plugins are looked for in, and looks again only once it is added.
fn add_folder(s: &mut Session, p: &Value) -> Result<Value> {
    // Trimmed here as `folders` trims it, so the path checked by the caller is the one that is stored.
    let path = crate::commands::text(p, "path").map(str::trim).filter(|f| !f.is_empty()).ok_or_else(|| Error::BadParam("'path' is required".into()))?;
    let added = crate::bounce::sub(s, "plugin.folders", &json!({"add": path}))?;
    // A build with nothing to look with keeps the folder and reports that it did not look.
    let rescanning = crate::bounce::sub(s, "plugin.rescan", &json!({})).is_ok();
    Ok(json!({"folders": added["folders"], "rescanning": rescanning}))
}

/// Where the host keeps what it found in each plugin file, so that a file it looked at before is not looked at again.
pub fn cache_path() -> Option<std::path::PathBuf> {
    crate::autosave::data_dir().map(|dir| dir.join("plugins.json"))
}

/// What the host found when it last looked, for every session of the process: the desktop app
/// hands it over ([`set_installed`]); a build without a host finds nothing.
static INSTALLED: Mutex<Vec<Found>> = Mutex::new(Vec::new());

/// Hands over the installed plugins the host found.
pub fn set_installed(found: Vec<Found>) {
    *INSTALLED.lock().unwrap_or_else(PoisonError::into_inner) = found;
}

pub fn installed_plugins() -> Vec<Found> {
    INSTALLED.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

fn installed(_: &mut Session, _: &Value) -> Result<Value> {
    serde_json::to_value(installed_plugins()).map_err(|e| Error::Io(e.to_string()))
}

/// The installed plugin `plugin` names: one the host found, by its place in the list or by its
/// format, path and id.
fn found(p: &Value) -> Result<Found> {
    let list = installed_plugins();
    let named = p.get("plugin").ok_or_else(|| Error::BadParam("'plugin' is required".into()))?;
    match named.as_u64() {
        Some(i) => list.get(i as usize).cloned().ok_or_else(|| missing("installed plugin", i as usize)),
        None => {
            let wanted: Found = serde_json::from_value(
                json!({"instrument": false, "name": "", "format": named.get("format"), "path": named.get("path"), "id": named.get("id")}),
            )
            .map_err(|e| Error::BadParam(format!("'plugin' must name a format, path and id: {e}")))?;
            let same = |f: &&Found| f.format == wanted.format && f.path == wanted.path && f.id == wanted.id;
            list.iter().find(same).cloned().ok_or_else(|| Error::BadParam(format!("no installed plugin {} in {}", wanted.id, wanted.path)))
        }
    }
}

/// The file a plugin is loaded from, settled once where its path enters a project or the host: a relative path is taken
/// from the folder `base` names (the folder of the project it came in with), or from the working folder when there is
/// none. Grants do not change it, so the project, every loaded copy and every save name one file, and a loader is never
/// given a bare name to look up elsewhere.
pub(crate) fn settle_path(base: Option<&std::path::Path>, path: &str) -> String {
    if path.is_empty() || std::path::Path::new(path).is_absolute() {
        return path.to_string();
    }
    // A bare project file name has an empty parent: it names no folder, so the working folder is the base. A relative
    // folder (a project opened as `sessions/song.loopproj`) is taken from the working folder too, so the settled file is
    // absolute whatever path the project came in by.
    let cwd = std::env::current_dir().ok();
    let folder = match base.filter(|folder| !folder.as_os_str().is_empty()) {
        Some(folder) if folder.is_absolute() => Some(folder.to_path_buf()),
        Some(folder) => cwd.map(|cwd| cwd.join(folder)),
        None => cwd,
    };
    match folder {
        Some(folder) => folder.join(path).to_string_lossy().into_owned(),
        None => path.to_string(),
    }
}

/// The folder the project file at `path` lies in: the base its relative plugin files are settled onto. A bare file name
/// names no folder, so there is none (the working folder is used), and an empty one is never a base.
pub(crate) fn base_of(path: Option<&str>) -> Option<std::path::PathBuf> {
    path.map(std::path::Path::new).and_then(std::path::Path::parent).filter(|folder| !folder.as_os_str().is_empty()).map(std::path::Path::to_path_buf)
}

/// Settles the installed file of `plugin`, if it has one, as [`settle_path`] does. Every plugin that comes into a session
/// from outside (a channel or mixer state, a project) goes through here before the session holds it.
pub(crate) fn settle_plugin(plugin: &mut Plugin, base: Option<&std::path::Path>) {
    if let Some(hosted) = plugin.hosted.as_mut() {
        hosted.path = settle_path(base, &hosted.path);
    }
}

/// Adds the installed plugin `plugin` names: an instrument as a new channel (selected), an
/// effect on the mixer track `insert`.
fn add_installed(s: &mut Session, p: &Value) -> Result<Value> {
    let found = found(p)?;
    // The plugin file is opened to load it, so a confined session loads only one its read roots allow.
    s.check_read(std::path::Path::new(&found.path))?;
    if found.instrument {
        crate::commands::room_in_rack(s, 1)?;
    }
    let uid = crate::new_uid();
    let hosted = Hosted {
        format: found.format,
        path: settle_path(None, &found.path),
        id: found.id,
        name: found.name.clone(),
        vendor: found.vendor,
        state: String::new(),
        uid,
    };
    let plugin = Plugin::of_hosted(hosted, found.instrument);
    if found.instrument {
        let name = found.name.chars().take(64).collect();
        let i = s.edit().add_channel(Channel { name, plugin, ..Channel::default() }).ok_or_else(crate::commands::rack_full)?;
        s.channel = i;
        return Ok(json!({"channel": i, "id": s.project.channels.get(i).map(|c| c.id), "uid": uid}));
    }
    let insert = index(p, "insert", s.insert)?;
    let effects = &mut insert_mut(s, p)?.effects;
    if effects.len() >= MAX_EFFECTS {
        return Err(Error::BadParam(format!("a mixer track holds at most {MAX_EFFECTS} effects")));
    }
    effects.push(EffectSlot { plugin, ..EffectSlot::default() });
    Ok(json!({"insert": insert, "slot": effects.len() - 1, "uid": uid}))
}

/// Makes `plugin`, a clone of one of the project's, a copy with the settings that one has now: an
/// installed plugin is loaded anew for it. Answers a warning when that one could not give them:
/// `kept` (the copy, the file) has the ones it was last saved with.
pub(crate) fn copied(s: &Session, plugin: &mut Plugin, kept: &str) -> Option<String> {
    let hosted = plugin.hosted.as_mut()?;
    let mut loaded = hosted.clone();
    let unkept = s.with_renderer(|r| r.hosts()).keep(&mut loaded).err();
    hosted.state = loaded.state;
    hosted.uid = 0;
    unkept.map(|why| unkept_warning(&hosted.name, why, kept))
}

/// Writes the state each loaded copy has now into the project, so that what is written to disk
/// is what is heard. No undo step: the plugins' own editors changed it, not a command. Answers the
/// uids of the plugins whose state it could not keep, and why ([`too_large_warnings`]).
pub(crate) fn store_states(s: &mut Session) -> Vec<(u64, Unkept)> {
    if s.project.hosted().next().is_none() {
        return Vec::new();
    }
    let mut project = (*s.project).clone();
    let (changed, too_large) = store_heard(s, &mut project);
    if changed > 0 {
        s.project = Arc::new(project);
    }
    too_large
}

/// Writes the state each loaded copy has into `project`, a copy of the open project: a copy is matched with the entry
/// it was loaded for (the settled path it stores, see [`settle_path`]). Answers how many entries changed, and the
/// copies whose state was not kept.
pub(crate) fn store_heard(s: &Session, project: &mut Project) -> (usize, Vec<(u64, Unkept)>) {
    let hosts = s.with_renderer(|r| r.hosts());
    let (mut changed, mut too_large) = (0, Vec::new());
    for entry in project.hosted_mut() {
        let mut loaded = entry.clone();
        match hosts.keep(&mut loaded) {
            Ok(kept) => {
                changed += usize::from(kept);
                entry.state = loaded.state;
            }
            Err(why) => too_large.push((entry.uid, why)),
        }
    }
    (changed, too_large)
}

/// A warning for each plugin of `project` among `unkept`, whose state is more than a project keeps
/// or that failed to give it: `kept` (the file, the package) has the one the project held before.
pub(crate) fn too_large_warnings(project: &loopcraft_project::Project, unkept: &[(u64, Unkept)], kept: &str) -> Vec<String> {
    let named = project.hosted().filter_map(|h| unkept.iter().find(|(uid, _)| *uid == h.uid).map(|(_, why)| (h, why)));
    named.map(|(h, why)| unkept_warning(&h.name, *why, kept)).collect()
}

/// The warning for the plugin `name`, whose current state `kept` could not have for `why`.
fn unkept_warning(name: &str, why: Unkept, kept: &str) -> String {
    let why = match why {
        Unkept::TooLarge => "its settings are too large to keep",
        Unkept::Failed => "it failed to give its current settings",
    };
    format!("{name}: {why} (the {kept} has the ones it was last saved with)")
}

/// The open project turns from `left` into `now`, by a command, a step of the history or a project
/// replaced: the installed plugins of `left` that `now` has no longer lose their running copies.
/// `step`, the project the history keeps for an undo (from before `left` when a gesture goes on),
/// and the start of each script running, which a failed script goes back to, keep the settings
/// those have now: an undo, or the failure, loads them again with those. One that cannot give
/// them comes back with those the project held, and the command that let go of it says so.
pub(crate) fn let_go(s: &mut Session, left: &Project, step: Option<&mut Arc<Project>>, now: &Project) {
    let removed = |hosted: &&Hosted| !now.hosted().any(|h| h.uid == hosted.uid);
    if !left.hosted().any(|h| removed(&h)) {
        return;
    }
    let hosts = s.with_renderer(|r| r.hosts());
    let mut gone: Vec<Hosted> = left.hosted().filter(removed).cloned().collect();
    let kept = if step.is_some() { "undo step" } else { "script's start" };
    for hosted in &mut gone {
        let mut loaded = hosted.clone();
        match hosts.keep(&mut loaded) {
            Ok(_) => hosted.state = loaded.state,
            Err(why) => s.unkept.push(unkept_warning(&hosted.name, why, kept)),
        }
    }
    for to in step.into_iter().chain(&mut s.scripts.bases) {
        carry(|| gone.iter(), to);
    }
}

/// Brings the installed plugins `to`, a project of the history, shares with `now` to the state
/// `now` keeps: theirs may be from before it was last stored, and still have to be loaded.
pub(crate) fn carry_states(now: &Project, to: &mut Arc<Project>) {
    carry(|| now.hosted(), to);
}

/// Brings into `to` the settings the installed plugins `from` names have there.
fn carry<'a, I: Iterator<Item = &'a Hosted>>(from: impl Fn() -> I, to: &mut Arc<Project>) {
    let newer = |hosted: &Hosted| from().find(|h| h.uid == hosted.uid && h.state != hosted.state);
    if to.hosted().any(|h| newer(h).is_some()) {
        for hosted in Arc::make_mut(to).hosted_mut() {
            if let Some(newer) = newer(hosted) {
                hosted.state.clone_from(&newer.state);
            }
        }
    }
}

/// Brings into `to`, the project a failed script goes back to, the settings `kept` (the script's
/// start, with those of the plugins it let go of as they ran then) has for the installed plugins
/// that play no longer: those the open project has no longer, and those it brought back (by an
/// undo) that are not loaded again yet. They load again with those. The others play on, and keep
/// the settings the project had.
pub(crate) fn carry_removed(s: &Session, kept: &Project, to: &mut Arc<Project>) {
    let hosts = s.with_renderer(|r| r.hosts());
    let gone = |h: &&Hosted| !s.project.hosted().any(|l| l.uid == h.uid) || !s.loaded_as(&hosts, h);
    carry(|| kept.hosted().filter(gone), to);
}

/// Gives the plugins of `to` the state they have in `from`.
pub(crate) fn copy_states(from: &loopcraft_project::Project, to: &mut loopcraft_project::Project) {
    for entry in to.hosted_mut() {
        if let Some(now) = from.hosted().find(|now| (now.uid, now.format, &now.path, &now.id) == (entry.uid, entry.format, &entry.path, &entry.id)) {
            entry.state.clone_from(&now.state);
        }
    }
}

/// Gives the plugins of `to` the state a save stored in `stored` over the one they had in
/// `unstored`; a plugin whose state in `to` is another one (loaded before or after) keeps it.
pub(crate) fn carry_stored(unstored: &loopcraft_project::Project, stored: &loopcraft_project::Project, to: &mut loopcraft_project::Project) {
    let same = |a: &Hosted, b: &Hosted| (a.uid, a.format, &a.path, &a.id) == (b.uid, b.format, &b.path, &b.id);
    for entry in to.hosted_mut() {
        if let (Some(was), Some(now)) = (unstored.hosted().find(|h| same(h, entry)), stored.hosted().find(|h| same(h, entry)))
            && entry.state == was.state
        {
            entry.state.clone_from(&now.state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loopcraft_project::PluginKind;

    fn found(id: &str, instrument: bool) -> Found {
        Found { format: Format::Clap, path: "c:/plugins/maker.clap".into(), id: id.into(), name: id.to_uppercase(), vendor: "Maker".into(), instrument }
    }

    /// The same list for every test: they share the process's.
    fn install() {
        set_installed(vec![found("synth", true), found("verb", false)]);
    }

    /// A confined session whose read grants do not cover a plugin's file keeps the plugin in the project, and
    /// names it in the result of the command that runs with it: it is not loaded.
    #[test]
    fn a_plugin_outside_the_read_grants_is_named_and_kept_unloaded() {
        crate::scope::isolate();
        let dir = std::env::temp_dir().join(format!("loopcraft-hosted-grant-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let roots = craft_mcp::roots::Roots::required(std::slice::from_ref(&dir), std::slice::from_ref(&dir)).unwrap();
        let mut s = Session::default().with_read_roots(roots);
        let outside = std::env::temp_dir().join("elsewhere-grant").join("maker.clap");
        let hosted = Hosted { path: outside.to_string_lossy().into(), id: "synth".into(), name: "SYNTH".into(), uid: 7, ..Hosted::default() };
        s.edit().channels[0].plugin = Plugin::of_hosted(hosted, true);
        let out = s.execute("options.get", &json!({})).unwrap();
        let named = out["warnings"].as_array().map(|list| list.iter().filter_map(Value::as_str).any(|w| w.starts_with("SYNTH: its plugin file is outside")));
        assert_eq!(named, Some(true), "the plugin is named in the result");
        assert_eq!(s.project.hosted().count(), 1, "the project keeps the plugin's entry");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every renderer's copy of a confined session's project leaves out the plugin its read grants do not cover,
    /// and the project keeps it: the offline renders, the export and the audio editor's effects take theirs
    /// from the same gate as the realtime renderer.
    #[test]
    fn every_renderer_copy_leaves_out_a_plugin_outside_the_read_grants() {
        crate::scope::isolate();
        let dir = std::env::temp_dir().join(format!("loopcraft-hearable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let roots = craft_mcp::roots::Roots::required(std::slice::from_ref(&dir), std::slice::from_ref(&dir)).unwrap();
        let mut s = Session::default().with_read_roots(roots);
        let outside = std::env::temp_dir().join("elsewhere-hearable").join("maker.clap");
        let hosted = Hosted { path: outside.to_string_lossy().into(), id: "synth".into(), name: "SYNTH".into(), uid: 11, ..Hosted::default() };
        s.edit().channels[0].plugin = Plugin::of_hosted(hosted, true);
        assert_eq!(s.hearable(&s.project).hosted().count(), 0, "the renderer's copy has no such plugin");
        assert_eq!(s.project.hosted().count(), 1, "the project keeps it");
        let mut slot = EffectSlot { plugin: s.project.channels[0].plugin.clone(), ..Default::default() };
        s.hearable_plugin(&mut slot.plugin);
        assert!(slot.plugin.hosted.is_none(), "an effect's copy is left out the same way");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A project in a relative folder settles its relative plugin file under the working folder, so the loader is never
    /// given a path that is still relative: `sessions/song.loopproj` with `plugins/synth.clap` names
    /// `<working folder>/sessions/plugins/synth.clap`, the file the project's copies load.
    #[test]
    fn a_plugin_beside_a_relative_project_folder_settles_under_the_working_folder() {
        let cwd = std::env::current_dir().unwrap();
        let expected = cwd.join("sessions").join("plugins").join("synth.clap");
        let settled = settle_path(Some(std::path::Path::new("sessions")), "plugins/synth.clap");
        assert_eq!(std::path::Path::new(&settled), expected, "settled from a relative folder");
        let mut s = Session::default();
        let mut project = (*s.project).clone();
        let hosted = Hosted { path: "plugins/synth.clap".into(), id: "synth".into(), name: "SYNTH".into(), uid: 12, ..Hosted::default() };
        project.channels[0].plugin = Plugin::of_hosted(hosted, true);
        s.replace_project(project, Some("sessions/song.loopproj".into())).unwrap();
        let kept = s.project.hosted().next().map(|h| std::path::PathBuf::from(&h.path));
        assert_eq!(kept, Some(expected), "the project keeps the settled file, not `sessions/plugins/synth.clap`");
    }

    #[test]
    fn a_state_goes_only_to_the_same_plugin() {
        let playing = |path: &str, state: &str| {
            let mut project = loopcraft_project::Project::default();
            let hosted = Hosted { path: path.into(), id: "synth".into(), state: state.into(), uid: 7, ..Hosted::default() };
            project.channels[0].plugin = Plugin::of_hosted(hosted, true);
            project
        };
        for (path, state) in [("a.clap", "bmV3"), ("b.clap", "b2xk")] {
            let mut began = playing(path, "b2xk");
            copy_states(&playing("a.clap", "bmV3"), &mut began);
            assert_eq!(began.hosted().next().unwrap().state, state, "{path}");
        }
    }

    #[test]
    fn an_installed_instrument_becomes_a_channel_and_an_effect_a_slot_each_with_a_uid_of_its_own() {
        install();
        let mut s = Session::default();
        let added = s.execute("plugin.addInstalled", &json!({"plugin": 0})).unwrap();
        let channel = &s.project.channels[added["channel"].as_u64().unwrap() as usize];
        assert_eq!((channel.plugin.kind, channel.name.as_str(), channel.plugin.name()), (PluginKind::HostedInstrument, "SYNTH", "SYNTH"));
        let named = json!({"plugin": {"format": "clap", "path": "c:/plugins/maker.clap", "id": "verb"}, "insert": 1});
        let slot = s.execute("plugin.addInstalled", &named).unwrap();
        assert_eq!(slot["slot"], 0);
        assert_eq!(s.project.mixer[1].effects[0].plugin.kind, PluginKind::HostedEffect);
        assert_ne!(added["uid"], slot["uid"]);
        assert!(s.execute("plugin.addInstalled", &json!({"plugin": 9})).is_err());
        assert!(s.execute("plugin.addInstalled", &json!({"plugin": {"format": "vst3", "path": "x", "id": "verb"}})).is_err());
        assert_eq!(s.execute("plugin.installed", &json!({})).unwrap().as_array().unwrap().len(), 2);
        // Undo takes it away again, like any other edit.
        s.execute("edit.undo", &json!({})).unwrap();
        assert!(s.project.mixer[1].effects.is_empty());
    }

    #[test]
    /// Favourites lead the list, hidden plugins are not offered, and the folders stay as they were kept.
    fn favourites_come_first_hidden_plugins_are_not_offered_and_folders_are_kept() {
        install();
        let mut s = Session::default();
        // Synth (0) hidden, Verb (1) a favourite: the picker offers Verb alone, at its place in the list.
        s.execute("options.plugins", &json!({"installed": 0, "hidden": true})).unwrap();
        let marked = s.execute("options.plugins", &json!({"installed": 1, "favorite": true})).unwrap();
        assert_eq!((marked["favorite"].clone(), marked["key"].clone()), (json!(true), json!("clap:c:/plugins/maker.clap:verb")));
        let offered: Vec<(usize, String)> = offered().into_iter().map(|(n, f)| (n, f.id)).collect();
        assert_eq!(offered, vec![(1, "verb".to_string())]);
        let listed = s.execute("options.plugins", &json!({"open": true})).unwrap();
        assert_eq!(listed["installed"][0]["hidden"], json!(true));
        assert!(s.execute("options.plugins", &json!({"installed": 7, "hidden": true})).is_err());
        s.execute("options.plugins", &json!({"installed": 0, "hidden": false})).unwrap();
        s.execute("options.plugins", &json!({"installed": 1, "favorite": false})).unwrap();

        let dir = std::env::temp_dir().join(format!("loopcraft-plugin-folder-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let folder = dir.to_string_lossy().into_owned();
        assert_eq!(s.execute("plugin.folders", &json!({"add": folder})).unwrap()["folders"], json!([folder]));
        assert!(s.execute("plugin.folders", &json!({"add": dir.join("nope").to_string_lossy()})).is_err(), "only a folder that is there");
        // Padded, it is probed and stored as the trimmed folder, the one the desktop scan reads.
        assert_eq!(s.execute("plugin.folders", &json!({"add": format!("  {folder} ")})).unwrap()["folders"], json!([folder]));
        assert_eq!(s.execute("plugin.folders", &json!({"remove": folder})).unwrap()["folders"], json!([]));
        // Adding a folder that is not there fails before any look and keeps the list as it was.
        assert!(s.execute("plugin.addFolder", &json!({"path": dir.join("nope").to_string_lossy()})).is_err());
        let added = s.execute("plugin.addFolder", &json!({"path": folder})).unwrap();
        assert_eq!((added["folders"].clone(), added["rescanning"].clone()), (json!([folder]), json!(false)));
        assert_eq!(s.execute("plugin.folders", &json!({"remove": folder})).unwrap()["folders"], json!([]));
        std::fs::remove_dir_all(&dir).unwrap();
        // This build has nothing that looks for plugins, and says so.
        assert!(s.execute("plugin.rescan", &json!({})).is_err());
    }

    #[test]
    fn a_copied_channel_gets_a_copy_of_its_own() {
        install();
        let mut s = Session::default();
        let added = s.execute("plugin.addInstalled", &json!({"plugin": 0})).unwrap();
        s.execute("channel.clone", &json!({"channel": added["channel"]})).unwrap();
        assert!(s.project.uids_given(), "{:?}", s.project.hosted().map(|h| h.uid).collect::<Vec<_>>());
        assert_eq!(s.project.hosted().count(), 2);
    }
}
