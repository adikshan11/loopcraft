//! The LoopCraft command engine. A [`Session`] owns the project, its undo history, the audio
//! renderer and the serde view state. Every user-visible action is a registered [`Command`]; menus,
//! shortcuts, the CLI, the control channel and MCP all dispatch the same commands by id through
//! [`Session::execute`]. Nothing here depends on a UI toolkit.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use craft_mcp::roots::{Access, Roots};
use loopcraft_audio::{PlayMode, Renderer, SampleBank};
pub use loopcraft_audio::{SPECTRUM_BINS, Snapshot};
use loopcraft_dsp::{AudioBuffer, SoundFont};
use loopcraft_project::{Marker, Plugin, PluginKind, Project, Tick};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub mod arrange;
mod arrangements;
mod audiochain;
pub mod audioedit;
pub mod autoedit;
pub mod autosave;
pub mod bounce;
pub mod catalog;
mod chansettings;
mod chanstate;
mod clipcursor;
pub mod clips;
mod cliptrim;
mod commands;
pub mod composer;
pub mod controllers;
pub mod demo;
pub mod gridkeys;
pub mod hosting;
pub mod jobs;
pub mod library;
pub mod midiio;
pub mod package;
pub mod pads;
mod patterns;
pub mod perform;
pub mod pianoroll;
pub mod prefs;
pub mod presets;
pub mod recopts;
pub mod recording;
mod rollback;
mod routing;
pub mod scope;
pub mod scripts;
mod slicer;
pub mod songs;
pub mod steps;
mod stretch;
pub mod surface;
pub mod templates;
pub mod tempolane;
mod unpack;
pub mod userpresets;
pub mod views;
pub mod workspace;

pub use chanstate::CHANNEL_STATE_EXTENSION;
pub use commands::{Command, PLAYLIST_GRID};
pub use routing::{MAX_INSERTS, MIXER_STATE_EXTENSION, MixerLayout};

/// Every command, assembled once from the modules that define them. To add a group of commands,
/// write a module with its own `pub const COMMANDS: &[Command]` (using the `pub(crate)` helpers in
/// `commands.rs`) and list it here.
// One module per line, so branches that each add one merge cleanly.
#[rustfmt::skip]
pub static COMMANDS: std::sync::LazyLock<Vec<Command>> = std::sync::LazyLock::new(|| {
    [
        commands::CORE,
        autosave::COMMANDS,
        arrange::COMMANDS,
        arrangements::COMMANDS,
        clips::COMMANDS,
        presets::COMMANDS,
        recording::COMMANDS,
        recopts::COMMANDS,
        routing::COMMANDS,
        library::COMMANDS,
        bounce::COMMANDS,
        package::COMMANDS,
        pianoroll::COMMANDS,
        gridkeys::COMMANDS,
        steps::COMMANDS,
        prefs::COMMANDS,
        stretch::COMMANDS,
        hosting::COMMANDS,
        slicer::COMMANDS,
        pads::COMMANDS,
        views::COMMANDS,
        workspace::COMMANDS,
        controllers::COMMANDS,
        composer::COMMANDS,
        audioedit::COMMANDS,
        chansettings::COMMANDS,
        autoedit::COMMANDS,
        songs::COMMANDS,
        scripts::COMMANDS,
        templates::COMMANDS,
        tempolane::COMMANDS,
        userpresets::COMMANDS,
        chanstate::COMMANDS,
        patterns::COMMANDS,
        jobs::COMMANDS,
        midiio::COMMANDS,
        perform::COMMANDS,
        clipcursor::COMMANDS,
        surface::COMMANDS,
    ]
    .concat()
});

/// Native project file extension (JSON inside).
pub const PROJECT_EXTENSION: &str = "loopproj";

pub const LINKS: &[(&str, &str, &str)] = &[
    ("help.discord", "Join us on Discord", "https://discord.gg/artcraft"),
    ("help.website", "LoopCraft website", "https://getartcraft.com/apps/loopcraft"),
    ("help.artcraft", "ArtCraft", "https://getartcraft.com/"),
    ("help.apps", "All Crafting Apps", "https://getartcraft.com/apps"),
    ("help.github", "LoopCraft on GitHub", "https://github.com/storytold/loopcraft"),
    ("help.index", "Help index", "https://github.com/storytold/loopcraft#readme"),
    ("help.whatsNew", "What's new", "https://github.com/storytold/loopcraft/releases"),
    ("help.tutorials", "Tutorials", "https://github.com/storytold/loopcraft/tree/main/docs/manual"),
];

/// The most bytes read from one file: more is no project, sample or SoundFont, and may not fit in memory.
const MAX_FILE_BYTES: u64 = 1 << 31;

/// Reads a whole file a user, an agent or a project named. Only a regular file of a size that
/// fits is read: a device (`CON`, `/dev/zero`), a pipe or a folder is an error, never a read
/// that does not end or a buffer that does not fit.
pub(crate) fn read_file(path: impl AsRef<std::path::Path>) -> std::io::Result<Vec<u8>> {
    if regular_file(&path)? > MAX_FILE_BYTES {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the file is too large to load"));
    }
    std::fs::read(path)
}

/// The length of the regular file at `path`, told before it is opened: a device, a pipe or a folder
/// is an error.
pub(crate) fn regular_file(path: impl AsRef<std::path::Path>) -> std::io::Result<u64> {
    match std::fs::metadata(path)? {
        meta if meta.is_file() => Ok(meta.len()),
        _ => Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a file")),
    }
}

/// Decodes an audio file a project plays, with the cue markers a WAV holds. A capture the recorder
/// wrote (a take played from it), more than [`read_file`] reads whole or a file decodes to, is read
/// as it was written instead ([`recording::read_large_capture`]); any other file keeps those limits.
pub(crate) fn read_audio(path: &str, ext: Option<&str>) -> std::result::Result<(AudioBuffer, Vec<usize>), String> {
    if let Some(capture) = recording::read_large_capture(std::path::Path::new(path)) {
        return capture.map(|buf| (buf, Vec::new()));
    }
    let bytes = read_file(path).map_err(|e| e.to_string())?;
    let markers = loopcraft_audiofile::wav_markers(&bytes);
    loopcraft_audiofile::decode(bytes, ext).map(|buf| (buf, markers)).map_err(|e| e.to_string())
}

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    UnknownCommand(String),
    /// A parameter is missing, of the wrong type or out of range.
    BadParam(String),
    /// The addressed channel, pattern, note, clip, insert or effect doesn't exist.
    NotFound(String),
    Io(String),
}

impl std::fmt::Display for Error {
    /// Writes the message a host shows for the error.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::UnknownCommand(id) => write!(f, "unknown command '{id}'"),
            Error::BadParam(m) => write!(f, "bad parameter: {m}"),
            Error::NotFound(m) => write!(f, "not found: {m}"),
            Error::Io(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// Why a confined command may not replace the project while a take is open or armed.
const TAKE_PENDING_MESSAGE: &str = "a take is open or armed, and it is committed to the project it started in: another project cannot be opened, created or recovered from a confined request until it ends";

thread_local! {
    /// The commands that tried to replace the project on this thread: read only by the test that checks each is refused while a take is open.
    pub(crate) static REPLACERS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Notes a command that replaced the project, in tests only.
fn record_replacer(id: &str, replaced: bool) {
    if replaced && cfg!(test) {
        REPLACERS.with(|r| r.borrow_mut().push(id.to_string()));
    }
}

/// What playback can reach: the markers (a stop, pause, jump or record among them), the song's end (from its clips or its
/// end marker), the loop, whether it plays, song mode, the audio-record setting, the seeks that moved the song position
/// and the queued jump with where it goes. Playback itself advances the position, so the position is not compared, and
/// a change that touches none of these (a mixer level, say) is not a change of reach.
#[derive(Clone, PartialEq)]
struct Reach {
    markers: Vec<Marker>,
    song_len: Tick,
    loop_range: Option<(u32, u32)>,
    playing: bool,
    song_mode: bool,
    record_audio: bool,
    seeks: u64,
    jump: Option<(f64, f64)>,
}

/// The folders both lists cover, sorted: a folder of one that lies inside a folder of the other is kept, so a parent and
/// its subfolder cover the subfolder.
fn overlap(held: &[std::path::PathBuf], granted: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    let mut both: Vec<std::path::PathBuf> = Vec::new();
    for g in granted {
        for h in held {
            if g.starts_with(h) {
                both.push(g.clone());
            } else if h.starts_with(g) {
                both.push(h.clone());
            }
        }
    }
    both.sort();
    both.dedup();
    both
}

/// What the commands of one gesture share: the command and its `drag`.
fn gesture_key(id: &str, params: &Value) -> Option<String> {
    params.get("drag").and_then(Value::as_str).map(|drag| format!("{id}:{drag}"))
}

/// The colour theme. Serde data like the rest of the view, so agents can read and set it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    /// (A theme of earlier versions, Slate, is Charcoal now: files that name it load.)
    #[default]
    #[serde(alias = "slate")]
    Charcoal,
    Dark,
    Light,
}

impl Theme {
    pub const ALL: [Theme; 3] = [Theme::Charcoal, Theme::Dark, Theme::Light];

    /// The one after this in [`Theme::ALL`], round to the first.
    pub fn next(self) -> Theme {
        let at = Theme::ALL.iter().position(|t| *t == self).unwrap_or(0);
        Theme::ALL.get(at + 1).copied().unwrap_or(Theme::Charcoal)
    }
}

/// Which windows are open. Serde data so agents can read and drive it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct View {
    pub browser: bool,
    pub channel_rack: bool,
    pub piano_roll: bool,
    pub playlist: bool,
    pub mixer: bool,
    pub about: bool,
    /// The welcome window: where to start, what was open before and where to learn.
    pub welcome: bool,
    pub theme: Theme,
    /// The settings window: closed, or open on this tab.
    pub settings: Option<prefs::Tab>,
    /// The export dialog: closed, or open on these options.
    pub export: Option<package::RenderOptions>,
    /// The MIDI import dialog: closed, or open on a file and these options.
    pub midi_import: Option<midiio::Dialog>,
    /// The list of controller links, and the on-screen keyboard and pads.
    pub remote_control: bool,
    pub touch_controller: bool,
    /// Tools ▸ Control creator: the control surface, where its controls are added, named and linked.
    pub control_creator: bool,
    /// The pickers and the smaller tool windows.
    pub tools: views::Tools,
    /// The file settings, the plugin manager or the background options: closed, or the one that is open.
    pub workspace: Option<workspace::Window>,
    /// The riff machine and the chord progression tool, and what the Patterns menu asks of the
    /// playlist and the browser.
    pub composer: composer::State,
    /// The audio editor: the sampler channel it is open on, its selection and its settings.
    pub audio_editor: audioedit::State,
    /// The playlist's time selection and tool, and what its commands ask of the playlist.
    pub arrange: arrange::State,
    /// Instrument windows show the channel's note settings under the instrument's own.
    pub channel_settings: bool,
    /// The piano roll's switches, its time selection and its tool dialog.
    pub piano: pianoroll::State,
    /// How wide the mixer draws its strips.
    pub mixer_layout: MixerLayout,
    /// The channel rack's selected channels and the group it shows.
    pub rack: steps::State,
    /// The automation editor and the automation clip properties.
    pub automation: autoedit::State,
    /// How the workspace windows are laid out, which of them float, where and whether folded.
    pub layout: views::Layout,
    pub floating: views::Floating,
    pub frames: views::Frames,
    /// What edits snap to.
    pub snap: views::Snap,
}

impl Default for View {
    fn default() -> Self {
        View {
            browser: true,
            channel_rack: true,
            piano_roll: false,
            playlist: true,
            // (Under the channel rack on the tiled desk.)
            mixer: true,
            about: false,
            welcome: false,
            theme: Theme::default(),
            settings: None,
            export: None,
            midi_import: None,
            remote_control: false,
            touch_controller: false,
            control_creator: false,
            tools: views::Tools::default(),
            workspace: None,
            composer: composer::State::default(),
            audio_editor: audioedit::State::default(),
            arrange: arrange::State::default(),
            channel_settings: false,
            piano: pianoroll::State::default(),
            mixer_layout: MixerLayout::default(),
            rack: steps::State::default(),
            automation: autoedit::State::default(),
            layout: views::Layout::default(),
            floating: views::Floating::default(),
            frames: views::Frames::default(),
            snap: views::Snap::default(),
        }
    }
}

/// Guards a selection that names things by their place in the project (clips, notes, effect slots)
/// or by ids the project hands out again: it keeps the project the selection was made or last
/// brought in line with, so that its holder can tell when what it points into was changed behind
/// its back (an undo, a redo, a command from elsewhere) and let go rather than act on what took
/// those places.
#[derive(Clone, Default)]
pub struct Held(Option<Arc<Project>>);

impl Held {
    /// The project as it was when the selection was last kept, when it is another one by now.
    /// The selection counts as kept for the project as it is now.
    pub fn changed(&mut self, now: &Arc<Project>) -> Option<Arc<Project>> {
        self.0.replace(now.clone()).filter(|then| !Arc::ptr_eq(then, now))
    }

    /// Whether the part of the project the selection points into is no longer what it was when the
    /// selection was last kept: `same` compares that part of the project then and now.
    pub fn stale(&mut self, now: &Arc<Project>, same: impl FnOnce(&Project, &Project) -> bool) -> bool {
        self.changed(now).is_some_and(|then| !same(&then, now))
    }

    /// The holder has brought the selection in line with the project as it is now.
    pub fn keep(&mut self, now: &Arc<Project>) {
        self.0 = Some(now.clone());
    }
}

/// A command's answer with `warnings` added to those it gave (an answer of nothing becomes one of them).
/// Whether `plugin` is an installed plugin whose file `roots` do not cover: no renderer may load it.
fn unreadable_plugin(roots: &Roots, plugin: &loopcraft_project::Plugin) -> bool {
    plugin.hosted.as_ref().is_some_and(|hosted| !hosted.path.is_empty() && unreadable_path(roots, &hosted.path))
}

/// Whether a hosted plugin's file, or the bundle at it, may not be loaded under the read grants. A bundle is loaded
/// from the library inside it, so every link inside it must also resolve within the grants: a link in the bundle
/// that leads outside them is refused, as the file it names would be loaded.
fn unreadable_path(roots: &Roots, path: &str) -> bool {
    let path = std::path::Path::new(path);
    roots.check(path, Access::Read).is_err() || (path.is_dir() && !bundle_links_readable(roots, path))
}

/// Most entries looked at in one bundle, and the deepest folder looked into: a bigger or deeper bundle is refused.
const MAX_BUNDLE_ENTRIES: usize = 20_000;
const MAX_BUNDLE_DEPTH: usize = 12;

/// Whether every link in the bundle folder `dir` resolves within the read grants. Fails closed: an unreadable
/// entry, a folder too deep, or a bundle with too many entries is not readable.
fn bundle_links_readable(roots: &Roots, dir: &std::path::Path) -> bool {
    /// Checks the links in `dir` and in the folders under it, spending `budget` on each entry.
    fn walk(roots: &Roots, dir: &std::path::Path, depth: usize, budget: &mut usize) -> bool {
        if depth > MAX_BUNDLE_DEPTH {
            return false;
        }
        let Ok(entries) = std::fs::read_dir(dir) else { return false };
        for entry in entries {
            let Ok(entry) = entry else { return false };
            *budget = match budget.checked_sub(1) {
                Some(left) => left,
                None => return false,
            };
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else { return false };
            let link = meta.file_type().is_symlink();
            if link && roots.check(&path, Access::Read).is_err() {
                return false;
            }
            // A folder is walked whether it is one or a link to one: a link inside the folder it leads to may lead out.
            if (meta.is_dir() || (link && path.is_dir())) && !walk(roots, &path, depth + 1, budget) {
                return false;
            }
        }
        true
    }
    let mut budget = MAX_BUNDLE_ENTRIES;
    walk(roots, dir, 0, &mut budget)
}

fn with_warnings(value: Value, warnings: Vec<String>) -> Value {
    if warnings.is_empty() {
        return value;
    }
    let mut value = if value.is_null() { json!({}) } else { value };
    if let Some(answer) = value.as_object_mut() {
        let listed = answer.entry("warnings").or_insert_with(|| json!([]));
        if let Some(list) = listed.as_array_mut() {
            list.extend(warnings.into_iter().map(Value::from));
        }
    }
    value
}

/// The last uid given to an installed plugin in this process. A running copy is known by its uid
/// and keeps its own settings, and the running copies are the process's (a fresh copy starts in
/// the state of the live one under its uid, `loopcraft_audio::hosted::set_live`), so every uid,
/// in any session, is taken from here ([`new_uid`]).
static LAST_UID: AtomicU64 = AtomicU64::new(0);

/// A uid no plugin of this process has had, taken at once: two sessions never get the same one.
pub(crate) fn new_uid() -> u64 {
    LAST_UID.fetch_add(1, Ordering::Relaxed).saturating_add(1)
}

/// `project`, come in from outside the session (a file, a host), as the session holds it: its
/// installed plugins are its own, never running copies some session has under the same uids.
fn adopted(mut project: Project) -> Arc<Project> {
    project.hosted_mut().for_each(|hosted| hosted.uid = 0);
    let mut project = Arc::new(project);
    prune(&mut project);
    project
}

/// Drops the note lists that hold nothing: a channel without notes in a pattern is one the
/// pattern does not list. Kept true of every project a session holds, so that a command which
/// only looked at a channel's notes, or took the last of them away, leaves the project as one
/// that never had them. A plugin without a uid of its own gets a new one ([`new_uid`]).
fn prune(project: &mut Arc<Project>) {
    if project.patterns.iter().any(|pattern| pattern.notes.values().any(Vec::is_empty)) {
        for pattern in &mut Arc::make_mut(project).patterns {
            pattern.notes.retain(|_, notes| !notes.is_empty());
        }
    }
    // A copied plugin plays a copy of its own.
    if !project.uids_given() {
        Arc::make_mut(project).give_uids(new_uid);
    }
}

const UNDO_LIMIT: usize = 200;
pub const DEFAULT_SAMPLE_RATE: f32 = 48000.0;

/// Equal-looking tracks and effects can still be different destinations for live audio.
fn same_project(a: &Arc<Project>, b: &Arc<Project>) -> bool {
    Arc::ptr_eq(a, b) || (**a == **b && loopcraft_project::same_effects(a, b))
}

/// Whether the edit from `a` to `b` changed what the channel rack shows, and what the mixer shows. Every field is
/// named, so a new one has to say here who shows it.
fn shown_in_panels(a: &Project, b: &Project) -> (bool, bool) {
    let Project {
        swing,
        beats_per_bar,
        beat_unit,
        channels,
        patterns,
        mixer,
        tempo,
        master_pitch,
        controllers,
        surface,
        jumps,
        play_cut_notes,
        // The file's own, and the playlist's.
        version: _,
        read_in_part: _,
        title: _,
        info: _,
        tracks: _,
        track_groups: _,
        clips: _,
        automation: _,
        markers: _,
        arrangements: _,
        arrangement: _,
    } = a;
    let both = (swing, beats_per_bar, beat_unit, tempo, master_pitch, jumps, play_cut_notes)
        != (&b.swing, &b.beats_per_bar, &b.beat_unit, &b.tempo, &b.master_pitch, &b.jumps, &b.play_cut_notes)
        || (channels, controllers, surface) != (&b.channels, &b.controllers, &b.surface);
    (both || *patterns != b.patterns, both || *mixer != b.mixer || !loopcraft_project::same_effects(a, b))
}

/// A project to step back or on to, its label, whether it put tracks elsewhere, its patterns' ids
/// and the mixer track selected in it.
type HistoryStep = (Arc<Project>, &'static str, bool, Arc<patterns::PatternIds>, usize);

pub struct Session {
    /// Checked at dispatch so that a script cannot bypass its caller's restrictions.
    command_guard: Option<Box<dyn Fn(&str, &Value) -> Result<Value> + Send + Sync>>,
    /// The folders an agent may read from, for the files a command finds by a name (a preset and
    /// what it plays) or reads from a project instead of being given: they are checked where they
    /// are opened.
    pub(crate) read_roots: Option<Roots>,
    /// The folders an agent may write to, for project-relative writes, package unpacking, exports
    /// and batch output: they are checked where the target is created or written.
    pub(crate) write_roots: Option<Roots>,
    /// The write folders of each confined request that started audio recording, one set per request.
    /// A take is checked against every set when it starts and when it is kept, because the bridge
    /// restores the previous roots before a frame starts the capture. Cleared once the take is kept
    /// and Record is off.
    pub(crate) record_roots: Vec<Vec<std::path::PathBuf>>,
    /// The desktop has a take open: its capture is still to be committed, so the pins stay even when Record
    /// is off and playback has stopped (a stop that disarms can come before the desktop ends the take).
    pub(crate) take_open: bool,
    /// The folder the take being kept is written to: the one of the project it started in (see `recording::take_dir`).
    pub(crate) take_dir: Option<std::path::PathBuf>,
    /// Set by `replace_project` and read by `run`: the command that ran replaced the project (see `run`).
    pub(crate) project_replaced: bool,
    /// Set by `replace_project` and read by `run`: a confined replacement met an open or armed take and was refused.
    pub(crate) replacement_refused: bool,
    /// The folders a marker arm of Record kept while it recorded no audio: the take that audio starts later is pinned to them.
    pub(crate) marker_grants: Option<Vec<std::path::PathBuf>>,
    /// The write folders of the last confined command that ran while playback was running or started it. A take that
    /// playback starts later (a record marker the song passes, a queued jump it lands on) is pinned to these, so it
    /// commits only inside what that command was granted. An unconfined command that starts or stops playback clears it.
    pub(crate) playback_grants: Option<Vec<std::path::PathBuf>>,
    pub project: Arc<Project>,
    /// Earlier states, oldest first, each with the label of the command that left it and whether
    /// that step put playlist tracks elsewhere: an undo or redo of such a step disarms the armed
    /// track, as the history keeps projects, not where each track went.
    undo: Vec<HistoryStep>,
    redo: Vec<HistoryStep>,
    /// Installed plugins whose files a confined session's grants did not cover: they stay out of the renderers'
    /// copy of the project for this session, also when a later command runs without the grants.
    denied_hosts: std::collections::BTreeSet<u64>,
    /// Project files (samples, soundfonts, impulse responses) a confined session's grants did not cover. A later load
    /// that is not confined (a take's commit, say) does not read them either, for this session.
    denied_files: std::collections::BTreeSet<String>,
    /// Session-only pattern identities, shared with history until the pattern order changes.
    pattern_ids: Arc<patterns::PatternIds>,
    /// How many times playlist tracks have been put elsewhere: by a command (insert, delete,
    /// move) or by an undo or redo of such a step. A command or script that changed it is one.
    pub(crate) track_edits: u64,
    /// Shared with the audio callback.
    pub renderer: Arc<Mutex<Renderer>>,
    bank: Arc<SampleBank>,
    /// How many times audio was registered under each sample name: what is drawn from a sample is
    /// made again when its audio is replaced under the same name.
    sample_revisions: std::collections::HashMap<String, u64>,
    /// The stretched sampler audio waiting to be made for the renderer.
    restretch: Arc<Mutex<stretch::Restretch>>,
    /// Selected pattern, channel and mixer insert.
    pub pattern: usize,
    pub channel: usize,
    pub insert: usize,
    /// The mixer tracks selected together, whose faders move as one: see [`Session::inserts`].
    /// Positions, so whatever renumbers the tracks ends it.
    pub together: Vec<usize>,
    /// How many times the mixer tracks may have been renumbered: moved, added or deleted, by an
    /// undo or redo, or by another project. What a UI keeps by a track's place was another's then.
    pub(crate) mixer_edits: u64,
    /// The [`Session::mixer_edits`] the renderer's meters were last installed at.
    metered: u64,
    pub song_mode: bool,
    pub metronome: bool,
    /// Saved preference and its track instance, retained while deletion can be undone.
    metronome_insert: Option<(i32, u64)>,
    monitor_insert: Option<(i32, u64)>,
    /// The mixer tracks in the order the project's file has them (as opened or last saved), by
    /// instance: the click's saved slot counts in this order, so a revert finds its track.
    saved_mixer: Vec<u64>,
    /// Playback goes at half the project's tempo, which stays as it is. Never saved.
    pub half_speed: bool,
    /// The region (start, end) in ticks that song-mode playback loops over.
    pub loop_range: Option<(u32, u32)>,
    /// The computer keyboard plays the selected channel.
    pub typing_keyboard: bool,
    /// With Record armed, Play also captures the audio input into the playlist.
    pub record_audio: bool,
    /// The live audio input is passed on to the output (through the mixer track the
    /// preferences name). Never remembered: a microphone left open beside speakers feeds back.
    pub monitor_input: bool,
    /// How recording behaves (the Options menu's switches), and the recording in progress.
    pub record: recopts::RecordOptions,
    pub live: recopts::Live,
    /// MIDI remote control and output: the switches, the last tweaked parameter, what waits for a controller.
    pub controllers: controllers::Controllers,
    pub view: View,
    pub path: Option<String>,
    pub dirty: bool,
    /// Bumped on every project change; UIs cache against it.
    pub revision: u64,
    /// The revision that last changed what the channel rack shows, and the one for the mixer: a clip dragged in the
    /// playlist moves neither, so neither panel is laid out again for it.
    pub rack_revision: u64,
    pub mixer_revision: u64,
    last_drag: Option<String>,
    /// Clock readings of the current run of tempo taps.
    pub(crate) taps: Vec<f64>,
    /// The revision the recovery copy holds.
    pub(crate) autosaved: Option<u64>,
    /// The recovery copy this session wrote or adopted, and the one it offered that waits for an answer.
    pub(crate) copy: Option<std::path::PathBuf>,
    pub(crate) offered: Option<std::path::PathBuf>,
    /// Notes cut or copied in the piano roll.
    pub(crate) clipboard: Vec<loopcraft_project::Note>,
    /// The steps of a channel rack row taken by `step.copyRow`.
    pub(crate) steps: Option<Vec<loopcraft_project::Note>>,
    /// Clips cut or copied in the playlist.
    pub(crate) clips: arrange::Clipboard,
    /// The jumps that follow the marker held in the `marker.set` drag going on.
    pub(crate) marker_drag: Option<arrange::MarkerDrag>,
    /// The effect slot copied in the mixer.
    effect_clip: Option<routing::CopiedEffect>,
    /// The commands that ran last, oldest first (Options ▸ Debugging log).
    pub(crate) log: std::collections::VecDeque<views::LogEntry>,
    /// What scripts answered, and the macro being recorded (View ▸ Script output).
    pub(crate) scripts: scripts::Console,
    /// The warnings for the installed plugins the command running let go of with older settings
    /// than they ran with ([`hosting::let_go`]): its answer gives them.
    pub(crate) unkept: Vec<String>,
    /// The project the rack's selection (channel ids) was last checked against.
    rack_held: Held,
    /// The most frames an export or a render to audio makes at once: a longer range is refused
    /// with an error rather than rendered for hours into memory the machine may not have.
    pub render_limit: usize,
    /// Projects opened and saved here go on the user's list of recent ones (File ▸ Recent). For
    /// hosts with a real user: a headless run leaves the list alone.
    pub keep_recent: bool,
    /// Exports and bounces running in the background ([`Session::poll_jobs`] carries them on).
    pub jobs: jobs::Jobs,
    /// The audio editor's edits not yet applied, and its clipboard.
    pub(crate) editing: audiochain::Editing,
    /// Performance mode: on or off, the launch quantisation, the clips' launch modes, the take.
    pub perform: perform::State,
}

impl Default for Session {
    fn default() -> Self {
        Session::new(Project::default())
    }
}

impl Session {
    /// Creates a new unconfined session around `project` with a fresh renderer and sample bank.
    pub fn new(mut project: Project) -> Self {
        autoedit::restore_placement_modes(&mut project);
        let project = adopted(project);
        let saved_mixer = project.mixer.iter().map(|t| t.instance).collect();
        let bank = Arc::new(SampleBank::new());
        let mut s = Session {
            command_guard: None,
            read_roots: None,
            write_roots: None,
            record_roots: Vec::new(),
            take_open: false,
            take_dir: None,
            project_replaced: false,
            replacement_refused: false,
            marker_grants: None,
            playback_grants: None,
            renderer: Arc::new(Mutex::new(Renderer::new(project.clone(), bank.clone(), DEFAULT_SAMPLE_RATE))),
            project,
            pattern_ids: Arc::default(),
            undo: Vec::new(),
            redo: Vec::new(),
            denied_hosts: std::collections::BTreeSet::new(),
            denied_files: std::collections::BTreeSet::new(),
            track_edits: 0,
            bank,
            sample_revisions: std::collections::HashMap::new(),
            restretch: Arc::default(),
            pattern: 0,
            channel: 0,
            insert: 0,
            together: Vec::new(),
            mixer_edits: 0,
            metered: 0,
            song_mode: false,
            metronome: false,
            metronome_insert: None,
            monitor_insert: None,
            saved_mixer,
            half_speed: false,
            loop_range: None,
            typing_keyboard: true,
            record_audio: false,
            monitor_input: false,
            record: recopts::RecordOptions::default(),
            live: recopts::Live::default(),
            controllers: controllers::Controllers::default(),
            view: View::default(),
            path: None,
            dirty: false,
            revision: 0,
            rack_revision: 0,
            mixer_revision: 0,
            last_drag: None,
            taps: Vec::new(),
            autosaved: None,
            copy: None,
            offered: None,
            clipboard: Vec::new(),
            steps: None,
            clips: arrange::Clipboard::default(),
            marker_drag: None,
            effect_clip: None,
            log: std::collections::VecDeque::new(),
            scripts: scripts::Console::default(),
            unkept: Vec::new(),
            rack_held: Held::default(),
            render_limit: loopcraft_audio::MAX_RENDER_FRAMES,
            keep_recent: false,
            jobs: jobs::Jobs::default(),
            editing: audiochain::Editing::default(),
            perform: perform::State::default(),
        };
        s.load_samples();
        s.sync();
        s
    }

    /// Runs `f` on the renderer (a poisoned lock is recovered: the renderer holds no invariants a
    /// panic could break beyond a glitched block). The audio callback plays a fade to silence for
    /// as long as this holds the renderer, so `f` reads, sets or swaps and leaves: what takes
    /// time or memory is made before and freed after (hand it out of `f` for that).
    pub fn with_renderer<T>(&self, f: impl FnOnce(&mut Renderer) -> T) -> T {
        f(&mut self.renderer.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Copy-on-write access for commands; [`Session::execute`] turns the change into an undo step.
    pub(crate) fn edit(&mut self) -> &mut Project {
        Arc::make_mut(&mut self.project)
    }

    pub fn play_mode(&self) -> PlayMode {
        if self.song_mode { PlayMode::Song } else { PlayMode::Pattern(self.pattern) }
    }

    /// A warning for each installed plugin of the open project that a confined session may not load: its file
    /// is outside the read grants, so [`heard_project`] leaves it unloaded and the project keeps its entry.
    fn unloaded_plugins(&self) -> Vec<String> {
        let Some(roots) = &self.read_roots else { return Vec::new() };
        let hosts = self.with_renderer(|r| r.hosts());
        self.project
            .hosted()
            .filter(|hosted| !hosted.path.is_empty() && !self.loaded_as(&hosts, hosted))
            .filter(|hosted| unreadable_path(roots, &hosted.path))
            .map(|hosted| format!("{}: its plugin file is outside the agent's read grants, so it is not loaded", hosted.name))
            .collect()
    }

    /// The project the renderer hears. A confined session loads no plugin file its read grants do not cover: a
    /// hosted plugin outside them is heard as not installed, so its file is never opened (the project itself
    /// keeps it, as it was saved). A copy already loaded for this project stays as it is, with its state: a
    /// confined request does not rebuild it.
    fn heard_project(&self) -> Arc<Project> {
        let hosts = self.with_renderer(|r| r.hosts());
        let played = |plugin: &Plugin| plugin.hosted.as_ref().is_some_and(|hosted| self.loaded_as(&hosts, hosted));
        let changed = |plugin: &Plugin| {
            let mut heard = plugin.clone();
            self.heard_plugin(&mut heard, &played);
            heard != *plugin
        };
        if !self.project.plugins().any(changed) {
            return self.project.clone();
        }
        let mut heard = (*self.project).clone();
        for plugin in heard.plugins_mut() {
            self.heard_plugin(plugin, &played);
        }
        Arc::new(heard)
    }

    /// Whether `hosts` loads `hosted`: the copies are matched by the file they load, which the project stores as settled
    /// (see [`crate::hosting::settle_path`]), so the stored path is the one a renderer plays.
    fn loaded_as(&self, hosts: &loopcraft_audio::Hosts, hosted: &loopcraft_project::Hosted) -> bool {
        hosts.plays(hosted)
    }

    /// Makes `plugin` the copy a renderer loads. A confined session takes out one its read grants do not cover now
    /// (the grants decide what it may read at each request). An unconfined one takes out one whose denial a confined
    /// session remembered for its instance (see `denied_hosts`). Neither takes out a copy a renderer already plays.
    fn heard_plugin(&self, plugin: &mut Plugin, played: &dyn Fn(&Plugin) -> bool) {
        let denied = match &self.read_roots {
            Some(roots) => unreadable_plugin(roots, plugin),
            None => plugin.hosted.as_ref().is_some_and(|hosted| self.denied_hosts.contains(&hosted.uid)),
        };
        if denied && !played(plugin) {
            plugin.hosted = None;
        }
    }

    /// Remembers the denials of a confined session, per plugin instance (see `denied_hosts`). A denial lasts while its
    /// instance is in the project, and is lifted when the grants in force cover its file again.
    fn remember_denied_hosts(&mut self) {
        let installed: Vec<(u64, String)> =
            self.project.hosted().filter(|hosted| !hosted.path.is_empty()).map(|hosted| (hosted.uid, hosted.path.clone())).collect();
        self.denied_hosts.retain(|uid| installed.iter().any(|(id, _)| id == uid));
        let Some(roots) = self.read_roots.as_ref() else { return };
        for (uid, path) in &installed {
            if unreadable_path(roots, path) {
                self.denied_hosts.insert(*uid);
            } else {
                self.denied_hosts.remove(uid);
            }
        }
    }

    /// `project` as any renderer may hear it: for a confined session, a copy without the installed plugins
    /// whose files its read grants do not cover, and with the others' files as the grants resolve them. Every offline
    /// render takes its project from here, so no render loads such a plugin, whichever path asked for it.
    pub(crate) fn hearable(&self, project: &Project) -> Project {
        let mut heard = project.clone();
        for plugin in heard.plugins_mut() {
            self.hearable_plugin(plugin);
        }
        heard
    }

    /// Takes the installed plugin `plugin` out of what a renderer loads when a confined session may not read
    /// its file, and resolves the file of the others (see [`Session::heard_plugin`]). The plugin keeps its place
    /// and settings in the project it came from.
    pub(crate) fn hearable_plugin(&self, plugin: &mut loopcraft_project::Plugin) {
        self.heard_plugin(plugin, &|_| false);
    }

    /// Pushes the project, sample bank and play mode to the renderer: what the project needs is
    /// made between two short holds of it, and what it replaces is freed after the second.
    /// Stretched sampler audio and reverb impulse responses the project newly asks for follow
    /// from a worker: until they are there, the renderer plays what it has.
    pub(crate) fn sync(&mut self) {
        let last = |len: usize| len.saturating_sub(1);
        self.pattern = self.pattern.min(last(self.project.patterns.len()));
        self.channel = self.channel.min(last(self.project.channels.len()));
        self.insert = self.insert.min(last(self.project.mixer.len()));
        // Channels came or went, by whatever path: the id of one that is gone may be handed out
        // again, and must not come back selected.
        let ids = |project: &Project| project.channels.iter().map(|c| c.id).collect::<Vec<_>>();
        if self.rack_held.stale(&self.project, |then, now| ids(then) == ids(now)) {
            let now = ids(&self.project);
            self.view.rack.selected.retain(|id| now.contains(id));
            self.live.retain_channels(&now);
        }
        audioedit::check(self);
        // Audio takes are cut and placed at the real tempo: Record armed to capture audio plays at full speed.
        let half_speed = self.half_speed_active();
        // Each plugin left unloaded for the grants is named in the result of the command that brought
        // it in, once per warning: the result says why it sounds without it.
        for warning in self.unloaded_plugins() {
            if !self.unkept.contains(&warning) {
                self.unkept.push(warning);
            }
        }
        self.remember_denied_hosts();
        let (project, bank, mode, metronome) = (self.heard_project(), self.bank.clone(), self.play_mode(), self.metronome);
        let (lead_in, count_bars, recording) = (self.lead_in(), self.record.precount_bars, self.live.armed);
        let start = if self.record.remember_start { self.live.start } else { 0.0 };
        let performing = (self.perform.on, f64::from(self.perform.home));
        let (monitor, click) = self.follow_input_routes();
        let monitor = self.monitor_input.then_some(monitor as usize);
        let metronome_track = match click {
            -1 => Some(0),
            0 => None,
            insert => usize::try_from(insert).ok(),
        };
        let click_sound = prefs::with(|p| p.metronome_sound);
        // The tracks were renumbered: the peaks the meters gathered by place go with the project
        // they were heard in, or the next frame shows them on other tracks.
        let renumbered = std::mem::replace(&mut self.metered, self.mixer_edits) != self.mixer_edits;
        // Staged again while what it was staged from was swapped out meanwhile (plugins the worker
        // finished loading, which plan other delays; a device that opened at another rate).
        let (stretched, impulses, (hosts, rate), _replaced) = loop {
            let (basis, pos) = self.with_renderer(|r| (r.basis(), r.pos_ticks()));
            // shortcut: the loop marker ahead is looked for here, after a command; a song left to wrap
            // round by itself past its last loop marker passes the first until the next command.
            // Follow the playhead from the host's frame if that shows.
            let (loop_range, mut staged) = (self.looped(pos), Some(basis.stage(project.clone())));
            let installed = self.with_renderer(|r| {
                let staged = staged.take_if(|staged| r.current(staged))?;
                (r.metronome, r.click_sound, r.metronome_track) = (metronome, click_sound, metronome_track);
                r.set_half_speed(half_speed);
                r.set_monitor(monitor);
                if recording != r.recording {
                    r.recording_end = (!recording && r.playing).then(|| r.pos_ticks());
                }
                if recording != r.recording || mode != r.mode {
                    r.recording_start = (recording && r.playing).then(|| r.pos_ticks());
                }
                (r.lead_in, r.count_bars, r.recording, r.start) = (lead_in, count_bars, recording, start);
                r.set_loop(loop_range);
                r.mode = mode;
                r.perform(performing.0, performing.1);
                if renumbered {
                    r.forget_peaks();
                }
                Some((r.stretched(), r.impulses(), (r.hosts(), r.sample_rate()), (r.install(staged), r.set_bank(bank.clone()))))
            });
            if let Some(installed) = installed {
                break installed;
            }
            // (The stale staging goes here, off the renderer's lock.)
            drop(staged);
        };
        if !stretched.fits(&project, &bank) || !impulses.fits(&project, &bank) || !hosts.fits(&project, rate) {
            stretch::restretch(&self.restretch, &self.renderer, project, bank);
        }
    }

    /// The region song-mode playback goes round with the playhead at `tick`: the one the user
    /// set, else the one the loop marker ahead makes with the marker before it.
    pub fn looped(&self, tick: f64) -> Option<(u32, u32)> {
        self.loop_range.or_else(|| self.project.marker_loop(tick))
    }

    /// Seconds from the start of what plays (the pattern, or the song with its tempo automation) to `tick`.
    pub fn secs_at(&self, tick: f64) -> f64 {
        if self.song_mode { loopcraft_audio::song_secs(&self.project, tick) } else { tick * loopcraft_audio::ticks_to_secs(&self.project, 1) }
    }

    /// Decodes every file a plugin plays (audio, a SoundFont for its player, a convolution
    /// reverb's impulse response) that isn't in the bank yet. Missing or unreadable files stay
    /// silent (a reverb plays its synthesised space) and are reported, never fatal.
    pub(crate) fn load_samples(&mut self) -> Vec<String> {
        // (A denied file stays denied for the project it was denied in: `replace_project` clears the denials, and
        // an undo back to a project that names it does not lift one. A grant that covers it lifts it, in `load_files`.)
        let project = self.project.clone();
        self.load_files(project.plugins())
    }

    /// [`Session::load_samples`] for the files of `plugins` alone.
    fn load_files<'a>(&mut self, plugins: impl Iterator<Item = &'a Plugin>) -> Vec<String> {
        let (mut problems, mut tried) = (Vec::new(), std::collections::BTreeSet::new());
        for (plugin, path) in plugins.flat_map(|plugin| plugin.files().map(move |path| (plugin, path))) {
            let font = plugin.kind == PluginKind::SoundFont;
            // (A file that several pads or channels play is read, and reported, once.)
            if if font { self.bank.fonts.contains_key(path) } else { self.bank.contains_key(path) } || !tried.insert((path, font)) {
                continue;
            }
            // A file the grants refused stays unread for this project, also when this load is not confined. A confined
            // load whose grants read it now lifts the denial first.
            if self.denied_files.contains(path) {
                let readable = self.read_roots.as_ref().is_some_and(|roots| roots.check(std::path::Path::new(path), Access::Read).is_ok());
                if readable {
                    self.denied_files.remove(path);
                } else {
                    problems.push(format!("{path}: outside the agent's file grants, so it is not loaded"));
                    continue;
                }
            }
            if let Err(e) = self.check_read(std::path::Path::new(path)) {
                if self.read_roots.is_some() {
                    self.denied_files.insert(path.to_string());
                }
                problems.push(format!("{path}: {e}"));
                continue;
            }
            let ext = std::path::Path::new(path).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
            let loaded = if font {
                crate::read_file(path)
                    .map_err(|e| e.to_string())
                    .and_then(|bytes| loopcraft_audiofile::parse_sf2(&bytes).map(|parsed| self.add_soundfont(path, parsed)).map_err(|e| e.to_string()))
            } else {
                // The markers a WAV file holds are where a Slicer in Markers mode cuts it.
                crate::read_audio(path, ext.as_deref()).map(|(buf, markers)| self.add_marked_sample(path, buf, markers))
            };
            if let Err(e) = loaded {
                problems.push(format!("{path}: {e}"));
            }
        }
        problems
    }

    /// [`Session::load_samples`], and then a warning for each impulse response of `plugins` (the
    /// effects an operation just gave a file, or those of a project just opened) that cannot be
    /// played, or not at the output's rate, whether its file was read now or was in the bank
    /// already. A file is reported once.
    pub(crate) fn load_impulses(&mut self, plugins: &[Plugin]) -> Vec<String> {
        let problems = self.load_samples();
        self.check_impulses(plugins, problems)
    }

    /// [`Session::load_impulses`] for an effect just added, reading its own files alone: the rest of
    /// the project's missing files are neither tried again nor reported.
    pub(crate) fn load_added(&mut self, plugin: &Plugin) -> Vec<String> {
        let problems = self.load_files(std::iter::once(plugin));
        self.check_impulses(std::slice::from_ref(plugin), problems)
    }

    /// `problems`, with the warnings for the impulse responses of `plugins` that cannot be played.
    fn check_impulses(&mut self, plugins: &[Plugin], mut problems: Vec<String>) -> Vec<String> {
        let rate = self.with_renderer(|r| r.sample_rate()) as u32;
        for path in plugins.iter().filter(|p| p.kind == PluginKind::Convolution).flat_map(Plugin::files) {
            let told = format!("{path}: ");
            let why = self.bank.get(path).and_then(|audio| {
                loopcraft_audio::unplayable_impulse(audio)
                    .or_else(|| loopcraft_audio::impulse_rate_problem(audio.sample_rate, rate).map(|why| format!("{why}; the synthesised space plays")))
            });
            if let Some(why) = why
                && !problems.iter().any(|p| p.starts_with(&told))
            {
                problems.push(format!("{told}{why}"));
            }
        }
        problems
    }

    /// Registers decoded audio under `name` (the web app and tests have no file system).
    pub fn add_sample(&mut self, name: &str, buf: AudioBuffer) {
        self.add_marked_sample(name, buf, Vec::new());
    }

    /// [`Session::add_sample`] with the frames marked in the audio (a WAV file's cue points),
    /// where a Slicer in Markers mode cuts it.
    pub fn add_marked_sample(&mut self, name: &str, buf: AudioBuffer, mut markers: Vec<usize>) {
        let bank = Arc::make_mut(&mut self.bank);
        // The Slicer cuts at the transients: they are found here, once, not while notes play.
        bank.onsets.insert(name.to_string(), loopcraft_dsp::onsets(&buf).into());
        markers.sort_unstable();
        markers.dedup();
        if markers.is_empty() {
            bank.markers.remove(name);
        } else {
            bank.markers.insert(name.to_string(), markers.into());
        }
        bank.insert(name.to_string(), Arc::new(buf));
        *self.sample_revisions.entry(name.to_string()).or_default() += 1;
    }

    pub fn sample(&self, name: &str) -> Option<&Arc<AudioBuffer>> {
        self.bank.get(name)
    }

    /// The revision of the sample `name`: it changes each time audio is registered under the name
    /// ([`Session::add_sample`]), so a picture of the sample is redrawn only when the sample
    /// changes. 0 for a name with no audio.
    pub fn sample_revision(&self, name: &str) -> u64 {
        self.sample_revisions.get(name).copied().unwrap_or(0)
    }

    /// Registers a parsed SoundFont under `name`, as [`Session::add_sample`] does audio.
    pub fn add_soundfont(&mut self, name: &str, font: SoundFont) {
        Arc::make_mut(&mut self.bank).fonts.insert(name.to_string(), Arc::new(font));
    }

    /// Drops what the bank holds of each file in `paths`, so the next load reads it again, and the
    /// audio editor's edits of any of them: a file written where one was read before (a package
    /// unpacked into a folder that was removed and freed its name) must not play, or be edited
    /// from, what was read then.
    pub(crate) fn forget_files(&mut self, paths: &[String]) {
        audioedit::forget_files(self, paths);
        let held = |bank: &SampleBank, path: &String| bank.contains_key(path) || bank.fonts.contains_key(path);
        if !paths.iter().any(|path| held(&self.bank, path)) {
            return;
        }
        let bank = Arc::make_mut(&mut self.bank);
        for path in paths {
            let (audio, font) = (bank.remove(path), bank.fonts.remove(path));
            bank.onsets.remove(path);
            bank.markers.remove(path);
            if audio.is_some() || font.is_some() {
                // A picture of the old audio is redrawn even if the new file does not load.
                *self.sample_revisions.entry(path.clone()).or_default() += 1;
            }
        }
    }

    pub fn soundfont(&self, name: &str) -> Option<&Arc<SoundFont>> {
        self.bank.fonts.get(name)
    }

    /// The decoded audio and SoundFonts the project plays, as the renderer has them.
    pub fn bank(&self) -> Arc<SampleBank> {
        self.bank.clone()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    /// What can be undone (oldest first) and redone (next first), by command label.
    pub fn history(&self) -> (Vec<&'static str>, Vec<&'static str>) {
        (self.undo.iter().map(|e| e.1).collect(), self.redo.iter().rev().map(|e| e.1).collect())
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// The selected mixer tracks, ascending: those selected together while the selected insert is
    /// one of them, else the selected insert alone.
    pub fn inserts(&self) -> Vec<usize> {
        if self.together.contains(&self.insert) { self.together.clone() } else { vec![self.insert] }
    }

    /// Counts the times the mixer tracks may have been renumbered (see [`Session::together`]): a UI
    /// that keeps something by a track's place forgets it when this changes.
    pub fn mixer_edits(&self) -> u64 {
        self.mixer_edits
    }

    /// The mixer tracks went from `before` to the project now by the command `id`: when they may
    /// have been renumbered, those selected together are other tracks now, and the selection ends.
    fn renumbered(&mut self, before: &Project, id: &str) {
        if id == "mixer.moveInsert" || before.mixer.len() != self.project.mixer.len() {
            self.together.clear();
            self.mixer_edits = self.mixer_edits.wrapping_add(1);
        }
    }

    pub(crate) fn step_history(&mut self, back: bool) -> bool {
        let from = if back { &mut self.undo } else { &mut self.redo };
        let Some((mut p, label, moves_tracks, ids, insert)) = from.pop() else { return false };
        // The focus is an index: it follows its channel to where the step leaves it.
        let focus = self.project.channels.get(self.channel).map(|c| c.id);
        self.channel = p.channels.iter().position(|c| Some(c.id) == focus).unwrap_or(self.channel);
        // A step that moved, added or deleted mixer tracks selects the track the user had chosen
        // in the state it goes to: the same place may hold another track there.
        let instances = |project: &Project| project.mixer.iter().map(|t| t.instance).collect::<Vec<_>>();
        let selected = self.insert;
        if instances(&self.project) != instances(&p) {
            self.insert = insert;
        }
        // The armed track is an index too, but a step that put tracks elsewhere does not say
        // where: a take must not land on a track that was not armed. Stepping over it puts tracks
        // elsewhere again, which a command that undoes or redoes it is told by the count.
        if moves_tracks {
            self.view.arrange.armed = None;
            self.track_edits = self.track_edits.wrapping_add(1);
        }
        self.controllers.retain_waiting(|target| routing::same_target(&self.project, &p, target));
        let (left, mut was) = (self.project.clone(), self.project.clone());
        hosting::let_go(self, &left, Some(&mut was), &p);
        hosting::carry_states(&self.project, &mut p);
        self.project = p;
        let to = if back { &mut self.redo } else { &mut self.undo };
        to.push((was, label, moves_tracks, std::mem::replace(&mut self.pattern_ids, ids), selected));
        self.last_drag = None;
        self.scripts.stepped = self.scripts.stepped.wrapping_add(1);
        // The step may hold any number of mixer track moves (a script's), and tracks alike look the
        // same in either order: the tracks selected together may be others now.
        self.together.clear();
        self.mixer_edits = self.mixer_edits.wrapping_add(1);
        // A step can also swap identical patterns and remap their clips.
        self.view.arrange.pattern_picks = None;
        self.dirty = true;
        midiio::forget_places(self);
        self.live.follow_patterns(&|_| None);
        // What a control was last written at may be what the step takes back: nothing holds it on.
        self.live.automation.end();
        true
    }

    /// Refuses a confined replacement while a take is open or armed. The refusal is kept for `run`, which undoes the
    /// preferences the command saved. Every caller returns the error at once (`?`), so nothing after it runs.
    pub(crate) fn check_replacement(&mut self) -> Result<()> {
        if (self.read_roots.is_some() || self.write_roots.is_some()) && (self.take_open || self.live.armed) {
            self.replacement_refused = true;
            return Err(Error::Io(TAKE_PENDING_MESSAGE.into()));
        }
        Ok(())
    }

    /// Replaces the project (new, open): clears history and stops playback. Returns what had to be
    /// repaired in it and which of its samples did not load. Refused with an error while a take is open or armed (see
    /// `check_replacement`), before anything changes.
    pub(crate) fn replace_project(&mut self, mut project: Project, path: Option<String>) -> Result<Vec<String>> {
        // The one guard for every way a project is replaced (a command, a template, a demo, a recent file, a bounced
        // request), before anything below stops playback, cancels placing jobs or clears the recovery copy. A refusal is
        // not a replacement: nothing is marked as replaced.
        self.check_replacement()?;
        self.project_replaced = true;
        // The plugin files are settled once, where the project comes in: a relative one is taken from the folder the
        // project came from. Denials belong to the project they were made in, so a new project starts without any.
        let base = hosting::base_of(path.as_deref());
        for hosted in project.hosted_mut() {
            hosted.path = hosting::settle_path(base.as_deref(), &hosted.path);
        }
        self.denied_hosts.clear();
        self.denied_files.clear();
        // Whatever the project came from, it is held to what the commands keep true of it.
        let mut warnings = project.sanitise();
        autoedit::restore_placement_modes(&mut project);
        self.perform = perform::State::default();
        self.live.start = 0.0;
        self.with_renderer(|r| {
            r.perform(false, 0.0);
            r.start = 0.0;
            r.stop();
        });
        self.cancel_placing_jobs();
        self.metronome_insert = None;
        self.monitor_insert = None;
        // Its installed plugins are its own, not the running ones of the project it replaces.
        let project = adopted(project);
        // Those of the project it replaces go: only a script running, should it fail, has a use for
        // their settings, as it goes back to that project.
        if !self.scripts.bases.is_empty() {
            hosting::let_go(self, &self.project.clone(), None, &project);
        }
        self.project = project;
        self.saved_mixer = self.project.mixer.iter().map(|t| t.instance).collect();
        self.pattern_ids = Arc::default();
        self.view.composer.render = None;
        self.undo.clear();
        self.redo.clear();
        self.path = path;
        self.dirty = false;
        // The work it replaces was saved or discarded: its recovery copy goes with it.
        self.clear_autosave();
        self.controllers.forget();
        (self.pattern, self.channel, self.insert, self.song_mode, self.loop_range) = (0, 0, 0, false, None);
        self.together.clear();
        self.mixer_edits = self.mixer_edits.wrapping_add(1);
        // The tool in hand is the user's, not the project's.
        self.view.arrange = self.view.arrange.kept();
        self.view.rack = steps::State::default();
        self.live.retain_channels(&[]);
        midiio::forget_places(self);
        self.live.follow_patterns(&|_| None);
        autoedit::forget(self);
        // Its reverbs' impulse responses are checked whether they are read now or were in the bank.
        let reverbs: Vec<Plugin> = self.project.plugins().filter(|p| p.kind == PluginKind::Convolution).cloned().collect();
        warnings.extend(self.load_impulses(&reverbs));
        Ok(warnings)
    }

    /// Apply the host's command policy, including to nested commands in scripts. The guard answers the parameters
    /// the command runs with: a checked form may replace them (absolute paths), and what it answers is what runs.
    pub fn with_command_guard(mut self, guard: impl Fn(&str, &Value) -> Result<Value> + Send + Sync + 'static) -> Self {
        self.command_guard = Some(Box::new(guard));
        self
    }

    /// Holds the files a named preset or project reads to `roots`.
    pub fn with_read_roots(mut self, roots: Roots) -> Self {
        self.read_roots = Some(roots);
        self
    }

    /// Holds files created or modified by engine handlers (renders, recordings, unpacks, exports,
    /// batch output) to `roots`.
    pub fn with_write_roots(mut self, roots: Roots) -> Self {
        self.write_roots = Some(roots);
        self
    }

    /// Checks `path` against `roots` for `access` when confined; returns `path` as-is otherwise.
    pub(crate) fn check_root(roots: Option<&Roots>, path: &std::path::Path, access: Access) -> Result<std::path::PathBuf> {
        match roots {
            Some(roots) => roots.check(path, access).map_err(|e| Error::BadParam(e.to_string())),
            None => Ok(path.to_path_buf()),
        }
    }

    /// Checks `path` against the session's read roots when confined.
    pub(crate) fn check_read(&self, path: &std::path::Path) -> Result<std::path::PathBuf> {
        Self::check_root(self.read_roots.as_ref(), path, Access::Read)
    }

    /// Checks `path` against the session's write roots when confined, for a folder the command writes
    /// into: the write root itself is such a folder, so it is allowed.
    pub(crate) fn check_write_dir(&self, path: &std::path::Path) -> Result<std::path::PathBuf> {
        Self::check_root(self.write_roots.as_ref(), path, Access::Write)
    }

    /// Checks `path` against the session's write roots when confined.
    pub(crate) fn check_write(&self, path: &std::path::Path) -> Result<std::path::PathBuf> {
        let resolved = Self::check_root(self.write_roots.as_ref(), path, Access::Write)?;
        // A write folder is not a file to write: the staged copy of a write beside it would be outside it.
        if self.write_roots.as_ref().is_some_and(|roots| roots.write().iter().any(|root| root == &resolved)) {
            return Err(Error::BadParam(format!("{} is a write folder itself, not a file to write", resolved.display())));
        }
        Ok(resolved)
    }

    /// Runs a command by id. A failed command leaves the project untouched. Pass `"drag": "<key>"`
    /// in `params` to merge a continuous gesture (a knob drag) into one undo step. A confined
    /// session refuses a command that starts a take outside its write folders; the refusal is a
    /// failure of the command, so it leaves the project, history and Record as they were.
    pub fn execute(&mut self, id: &str, params: &Value) -> Result<Value> {
        self.execute_command(id, params)
    }

    /// [`Session::execute`] without the entry point's extra steps.
    fn execute_command(&mut self, id: &str, params: &Value) -> Result<Value> {
        // The guard's answer is what runs; the record of the command keeps the parameters as they were given.
        let checked = match &self.command_guard {
            Some(check) => Some(check(id, params)?),
            None => None,
        };
        let result = self.run(id, checked.as_ref().unwrap_or(params));
        if result.is_ok() {
            controllers::tweaked(self, id, params);
        }
        views::record(&mut self.log, id, params, result.as_ref().err());
        scripts::capture(self, id, params, result.is_ok());
        result
    }

    /// The pitch wheel of the selected channel is held at `amount` as a key is about to end the wait
    /// for input: the key starts at the pitch the take it opens will hold, if the wheel is recorded.
    pub fn expect_wheel(&mut self, amount: f32) {
        autoedit::expect_wheel(self, amount);
    }

    /// The project as the gesture in progress found it, the start of its undo step, when command `id` with `params`
    /// carries that gesture on.
    pub(crate) fn gesture_base(&self, id: &str, params: &Value) -> Option<&Arc<Project>> {
        let key = gesture_key(id, params)?;
        self.undo.last().filter(|_| self.last_drag.as_ref() == Some(&key)).map(|(began, ..)| began)
    }

    /// Runs command `id`, storing its result as one undo step. A failure, including a refused recording
    /// start, rolls the project, the selection and the armed track back to how they were.
    fn run(&mut self, id: &str, params: &Value) -> Result<Value> {
        let cmd = COMMANDS.iter().find(|c| c.id == id).ok_or_else(|| Error::UnknownCommand(id.to_string()))?;
        // Everything a refused command may change beyond the project, the selection, the history and the playhead
        // (see `rollback`): taken before anything runs, put back in one place. The live state and the controllers are
        // taken for every command, so no command that replaces the project can reset them unkept.
        let rolled = rollback::Rollback::take(self).for_replacement(self);
        // A save keeps the plugins' own state in the open project too, before the snapshot the
        // command is compared with: what is saved is no edit, but later undo steps, copies and
        // saves start from it.
        let mut unstored = self.project.clone();
        let too_large = if commands::saves(self, id, params) { hosting::store_states(self) } else { Vec::new() };
        let (mut before, selected, armed) = (self.project.clone(), (self.pattern, self.channel, self.insert), self.view.arrange.armed);
        patterns::identify_appended(self);
        let pattern_ids = self.pattern_ids.clone();
        let track_edits = self.track_edits;
        let drag = gesture_key(id, params);
        // A gesture-relative command applies its totals to the project as the gesture found it: a total clamps once.
        let mut from_base = false;
        if cmd.from_gesture_base
            && cmd.history
            && let Some(began) = self.gesture_base(id, params).cloned()
        {
            self.project = began;
            from_base = true;
        }
        autoedit::leaving(self, id, params);
        // Record and playback as the command found them: a confined command that starts a take it
        // may not keep fails here, inside this command, so the rollback below undoes the whole of it.
        let recording_before = (self.record_audio, self.live.armed, self.with_renderer(|r| r.playing), self.song_mode);
        // The playhead goes back too: a mode switch moves it to the start, which a refused take must not keep.
        let playhead_before = (self.live.start, self.with_renderer(|r| r.pos_ticks()));
        // What playback can reach, as the command found it: a command that changes it sets the grants (see `remember_playback_grants`).
        let reach_before = self.reach();
        // The undo and redo steps go back too: a refused step (an undo or redo that restores a record marker) must not keep the step it took.
        let history_before = (self.undo.clone(), self.redo.clone(), self.dirty);
        // A command may save preferences before a confined refusal undoes it: they go back too.
        let prefs_before = prefs::stored();
        // A take that is open or armed when the command runs is committed into the project it started in. A confined
        // command may not replace the project meanwhile: the bridge's open would receive the take (see `run` below).
        self.project_replaced = false;
        self.replacement_refused = false;
        let ran = (cmd.run)(self, params);
        let replaced = std::mem::take(&mut self.project_replaced);
        // `replace_project` refused the replacement before it changed anything (see there); the command that asked fails.
        let refused = std::mem::take(&mut self.replacement_refused);
        record_replacer(id, replaced || refused);
        let ran = if refused { Err(Error::Io(TAKE_PENDING_MESSAGE.into())) } else { ran };
        // Taken before the take check: a refused take puts the song mode back, so the mode the command left is read here.
        let mode_moved = self.song_mode != recording_before.3;
        // Only a take the grants refuse after the command ran undoes the preferences it saved: a command
        // that failed by itself keeps what it stored (`file.recent` removes a missing project and says so).
        let undo_prefs = ran.is_ok() || refused;
        let result = ran.and_then(|value| self.confine_started_recording(recording_before).map(|()| value));
        if result.is_ok() {
            self.remember_playback_grants(&reach_before);
        }
        if result.is_err() {
            // What it let go of comes back as it was.
            self.unkept.clear();
            if undo_prefs && prefs::revert(&prefs_before) {
                self.apply_prefs(&prefs_before);
                // The saved audio setting may differ from the live one (`options.recordAudio` changes only the session):
                // the live setting goes back as the command found it, so a refused take is never switched on again.
                self.record_audio = recording_before.0;
            }
            // A script that failed may have let go of installed plugins, which load again: it put
            // the project back with the settings they had. The gesture's start holds older ones,
            // and a save that failed left the project it stored, which goes back too.
            if !from_base && !Arc::ptr_eq(&before, &self.project) {
                hosting::carry_states(&self.project, &mut unstored);
            }
            // The selection and the armed track go back with the project: they may name what the
            // command made or moved before it failed. A save that failed stored nothing either.
            (self.project, (self.pattern, self.channel, self.insert), self.view.arrange.armed) = (unstored, selected, armed);
            self.pattern_ids = pattern_ids;
            rolled.restore(self);
            let (undo, redo, dirty) = history_before;
            (self.undo, self.redo) = (undo, redo);
            // A refused step (an undo or redo) that marked the project unsaved leaves it as it was. A script that
            // rolled back inside `script.run` sets the flag on purpose, so that one keeps what its rollback set.
            if id != "script.run" {
                self.dirty = dirty;
            }
            // A replacement that was refused cleared the recovery copy (`replace_project`). The project is back: unsaved
            // work it holds is written again, so a crash before the next autosave still offers it.
            if replaced {
                self.autosaved = None;
                self.copy = None;
                let _ = self.autosave();
            }
            let (start, tick) = playhead_before;
            let start_moved = self.live.start != start;
            self.live.start = start;
            // The renderer hears the restored mode and project before the playhead moves: a jump asked for while it
            // still plays in song mode waits for a later line instead of moving now.
            self.sync();
            // Playback that the refused command started is stopped, now that the state it came with is back.
            if !recording_before.2 && self.with_renderer(|r| r.playing) {
                self.with_renderer(|r| r.stop());
            }
            // Playback that was running keeps its place, unless the command moved the start or the mode (a switch to
            // song mode seeks to the start). A stopped transport only moves when the command ran it: it goes back.
            if start_moved || mode_moved || !recording_before.2 {
                let now = self.with_renderer(|r| r.pos_ticks());
                if now != tick {
                    self.with_renderer(|r| r.jump(tick));
                }
            }
            return result;
        }
        // A script running starts its one step from what was saved too, the states it loaded aside.
        // It is carried into each script's start as it happens: nothing is kept per save.
        if !Arc::ptr_eq(&unstored, &before) {
            for base in &mut self.scripts.bases {
                hosting::carry_stored(&unstored, &before, Arc::make_mut(base));
            }
        }
        // A gesture under way goes on from the project as it began, but with what was just saved.
        if !Arc::ptr_eq(&unstored, &before)
            && self.last_drag.is_some()
            && let Some((began, ..)) = self.undo.last_mut()
        {
            let was = began.clone();
            hosting::copy_states(&before, Arc::make_mut(began));
            self.live.take_begins_at(&was, began);
        }
        // A parameter moved while automation is recorded writes its curve too: the whole pass is one step.
        let (pass, failed) = autoedit::follow(self, id, params, &before);
        if !Arc::ptr_eq(&before, &self.project) {
            prune(&mut self.project);
            midiio::follow_channel(self);
            self.renumbered(&before, id);
            // Before the check below, which takes an edit that left the project as it was for none.
            pianoroll::follow(self);
        }
        // A command that took the project to edit and left it as it was has changed nothing: no
        // undo step, no unsaved work. (The whole project is compared, but only after the copy the
        // edit made of it anyway, and only as far as the first difference.) Effects that are the
        // same but not the same ones (a paste over its like, a copy moved past its original) are
        // a change: the renderer tells them apart. So is a track that took the armed one elsewhere
        // among tracks like it: an undo of the step disarms.
        if !Arc::ptr_eq(&before, &self.project) && same_project(&before, &self.project) && self.view.arrange.armed == armed && self.pattern_ids == pattern_ids {
            self.project = before.clone();
        }
        if !Arc::ptr_eq(&before, &self.project) {
            let (rack, mixer) = shown_in_panels(&before, &self.project);
            self.revision += 1;
            if rack {
                self.rack_revision = self.revision;
            }
            if mixer {
                self.mixer_revision = self.revision;
            }
            // A recorded pass is one undo step even for linked controller moves.
            if cmd.history || pass.is_some() {
                let drag = pass.or(drag);
                if drag.is_none() || drag != self.last_drag {
                    let (left, now) = (before.clone(), self.project.clone());
                    hosting::let_go(self, &left, Some(&mut before), &now);
                    if drag.is_some() && drag.as_deref() == self.live.take_key() {
                        self.live.take_began(&before);
                    }
                    self.undo.push((before, cmd.label, self.track_edits != track_edits, pattern_ids, selected.2));
                    if self.undo.len() > UNDO_LIMIT {
                        self.undo.remove(0);
                    }
                    self.last_drag = drag;
                } else {
                    // A plugin the gesture lets go of later leaves its settings in its step too,
                    // and one it put in on the way (not in the step) in each script's start.
                    if let Some(mut began) = self.undo.pop() {
                        let now = self.project.clone();
                        hosting::let_go(self, &before, Some(&mut began.0), &now);
                        self.undo.push(began);
                    }
                    if self.undo.last().is_some_and(|(began, _, _, ids, _)| same_project(began, &self.project) && ids == &self.pattern_ids) {
                        // The gesture is back where it began: its step would undo nothing. What it
                        // does next starts a step again.
                        self.undo.pop();
                        self.last_drag = None;
                    }
                }
                self.redo.clear();
                self.dirty = true;
            }
        }
        self.sync();
        // A plugin whose state is too large to keep is named: the file has the one it was last saved with.
        let failed = failed.into_iter().chain(hosting::too_large_warnings(&self.project, &too_large, "file")).chain(std::mem::take(&mut self.unkept)).collect();
        result.map(|value| with_warnings(value, failed))
    }

    /// The engine half of the control protocol (`engine.execute`, `engine.executeWithin`,
    /// `engine.executeConfined`, `engine.commands`, `engine.inspect`), shared by the running app
    /// and the headless MCP server. `None` when `method` isn't an engine method.
    pub fn control(&mut self, method: &str, p: &Value) -> Option<std::result::Result<Value, String>> {
        // A host with no frames of its own (the headless MCP server) carries its jobs on here.
        self.poll_jobs();
        Some(match method {
            "engine.execute" => self.execute_request(p),
            // Legacy read-only confinement method kept for older bridge clients.
            "engine.executeWithin" => self.execute_within(p, false),
            // Requires both read_roots and write_roots so an older app refuses rather than ignoring writes.
            "engine.executeConfined" => self.execute_within(p, true),
            "engine.commands" => Ok(COMMANDS
                .iter()
                .map(|c| json!({"id": c.id, "label": c.label, "menu": c.menu, "shortcut": prefs::shortcut_of(c.id), "scope": c.scope, "params": c.params}))
                .collect()),
            "engine.inspect" => Ok(self.inspect()),
            _ => return None,
        })
    }

    fn execute_request(&mut self, p: &Value) -> std::result::Result<Value, String> {
        let command = p.get("command").and_then(Value::as_str).ok_or("'command' is required")?;
        self.execute(command, p.get("params").unwrap_or(&json!({}))).map_err(|e| e.to_string())
    }

    /// [`Session::execute_request`] with the request's `read_roots` (and `write_roots`, required
    /// when `require_write` is true) in force while it runs.
    fn execute_within(&mut self, p: &Value, require_write: bool) -> std::result::Result<Value, String> {
        let folders = p.get("read_roots").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
        let folders: Vec<std::path::PathBuf> = folders.map(Into::into).collect();
        if folders.is_empty() {
            return Err("'read_roots' is required".into());
        }
        let read_roots = Roots::new(&folders, &[]).map_err(|e| e.to_string())?;
        let next_write = match p.get("write_roots") {
            None | Some(Value::Null) if require_write => return Err("'write_roots' is required".into()),
            None | Some(Value::Null) => None,
            Some(value) => {
                let list = value.as_array().ok_or("'write_roots' must be an array of paths")?;
                let mut paths = Vec::with_capacity(list.len());
                for item in list {
                    let s = item.as_str().ok_or("'write_roots' entries must be strings")?;
                    paths.push(std::path::PathBuf::from(s));
                }
                if paths.is_empty() {
                    return Err("'write_roots' must not be empty".into());
                }
                Some(Roots::new(&[], &paths).map_err(|e| e.to_string())?)
            }
        };
        let own_read = self.read_roots.replace(read_roots);
        let own_write = if let Some(write_roots) = next_write { Some(self.write_roots.replace(write_roots)) } else { None };
        let reply = self.execute_request(p);
        self.read_roots = own_read;
        if let Some(prev) = own_write {
            self.write_roots = prev;
        }
        reply
    }

    /// What playback can reach now (see [`Reach`]).
    fn reach(&self) -> Reach {
        let (playing, seeks, jump) = self.with_renderer(|r| (r.playing, r.seek_count(), r.jump_target()));
        Reach {
            markers: self.project.markers.clone(),
            song_len: self.project.song_len(),
            loop_range: self.loop_range,
            playing,
            song_mode: self.song_mode,
            record_audio: self.record_audio,
            seeks,
            jump,
        }
    }

    /// Whether playback is idle in the full sense: nothing plays, no jump waits for its line and no passed Record is still
    /// to be taken by the desktop. Only then do the grants go; a pause, a queued jump or a pending record keeps them.
    fn playback_idle(&self) -> bool {
        self.with_renderer(|r| !r.playing && r.jump_target().is_none() && !r.record_pending())
    }

    /// Remembers what a confined command grants the takes that playback starts later. A confined command that changed
    /// what playback can reach ([`Reach`]) sets `playback_grants` to the write folders it was given, narrowed by any
    /// grants still held: a second such command keeps only the folders both were given, so it never widens them. A
    /// command that leaves playback's reach alone, such as a browser search, changes nothing. The grants are forgotten
    /// only when playback is idle in the full sense ([`Session::playback_idle`]), by any command.
    fn remember_playback_grants(&mut self, reach_before: &Reach) {
        if self.playback_idle() {
            self.playback_grants = None;
            return;
        }
        if self.read_roots.is_none() && self.write_roots.is_none() {
            return;
        }
        if self.reach() == *reach_before {
            return;
        }
        let granted = self.write_roots.as_ref().map(|roots| roots.write().to_vec()).unwrap_or_default();
        self.playback_grants = Some(match self.playback_grants.take() {
            Some(held) => overlap(&held, &granted),
            None => granted,
        });
    }

    /// After a command in a confined session (read or write roots set): when it starts a take, the take is pinned to the
    /// session's write folders. A refused folder, or a session without write folders, undoes the command: audio recording,
    /// Record and playback go back to `before`, and playback the command started is stopped.
    /// `before` is audio recording, Record, playback and song mode as they were when the command began. A take starts when
    /// Record is armed by the command, or when the command has Record armed and makes playback run with audio recording on.
    /// A take that playback starts later is pinned by `recopts` from `playback_grants`, not here.
    /// Clears the pins once no take can start: Record is off, nothing plays and the desktop has no take open.
    fn confine_started_recording(&mut self, before: (bool, bool, bool, bool)) -> Result<()> {
        let (audio_before, armed_before, playing_before, song_before) = before;
        let recording = self.record_audio && self.live.armed;
        let playing = self.with_renderer(|r| r.playing);
        let arming = recording && !(audio_before && armed_before);
        let playing_take = recording && playing && !(audio_before && armed_before && playing_before);
        let started = arming || playing_take;
        // Pins last while Record is armed or playback runs (a marker may arm it). Once both have stopped, a
        // take that never came holds nothing, so a later request is not checked against this one's folders.
        if !self.live.armed && !playing && !self.take_open {
            self.record_roots.clear();
        }
        // Folders a marker arm kept while it recorded no audio pin the take that audio starts now, from the desktop or a
        // confined request alike. Record going off forgets them.
        // The folders are kept until the pin succeeds: a refused start leaves them for the next request, wider or from the desktop.
        let marker_folders = if started { self.marker_grants.clone() } else { None };
        if !self.live.armed {
            self.marker_grants = None;
        }
        if let Some(folders) = marker_folders {
            let pinned = self.pin_record_roots(&folders).inspect_err(|_| {
                (self.record_audio, self.live.armed, self.song_mode) = (audio_before, armed_before, song_before);
            });
            if pinned.is_ok() {
                self.marker_grants = None;
                self.take_dir = self.recordings_dir().ok();
            }
            return pinned;
        }
        if !started {
            return Ok(());
        }
        // A take records the folder of the project it starts in, pinned or not: its commit is kept there (`recording::take_dir`).
        if self.read_roots.is_none() && self.write_roots.is_none() {
            self.take_dir = self.recordings_dir().ok();
            return Ok(());
        }
        let folders: Vec<std::path::PathBuf> = self.write_roots.as_ref().map(|roots| roots.write().to_vec()).unwrap_or_default();
        // Only the session's flags go back here: the renderer hears the whole state once `run` has restored it.
        let pinned = self.pin_record_roots(&folders).inspect_err(|_| {
            (self.record_audio, self.live.armed, self.song_mode) = (audio_before, armed_before, song_before);
        });
        if pinned.is_ok() {
            self.take_dir = self.recordings_dir().ok();
        }
        pinned
    }

    /// Tells the session that a take is open in the desktop (`true`) or has been ended (`false`). An open take's
    /// pinned folders stay until it is committed, so a command that stops it cannot leave it unchecked.
    pub fn set_take_open(&mut self, open: bool) {
        self.take_open = open;
        if open {
            self.take_dir = self.recordings_dir().ok();
        }
    }

    /// Why a requested half speed is temporarily inactive, if it is.
    pub fn half_speed_suspended(&self) -> Option<&'static str> {
        (self.half_speed && self.live.armed && self.record_audio && self.song_mode).then_some("Audio recording is armed in Song mode")
    }

    /// Whether the transport currently plays at half speed.
    pub fn half_speed_active(&self) -> bool {
        self.half_speed && self.half_speed_suspended().is_none()
    }

    /// Everything an agent needs to verify its work without a screenshot.
    pub fn inspect(&self) -> Value {
        // Room for the meters and the scope is made here, not while the renderer is held.
        let mut heard = Snapshot { peaks: Vec::with_capacity(self.project.mixer.len().max(1)), scope: Vec::with_capacity(128), ..Snapshot::default() };
        self.with_renderer(|r| r.snapshot(&mut heard));
        let Snapshot { playing, tick: pos, peaks, lanes, load, voices, .. } = heard;
        json!({
            "project": &*self.project,
            "selection": {"pattern": self.pattern, "channel": self.channel, "insert": self.insert, "inserts": self.inserts()},
            "transport": {"playing": playing, "tick": pos, "mode": if self.song_mode { "song" } else { "pattern" }, "loop": self.looped(pos).map(|(start, end)| json!({"start": start, "end": end})), "metronome": self.metronome, "half_speed": self.half_speed, "half_speed_active": self.half_speed_active(), "half_speed_suspended": self.half_speed_suspended(), "typing_keyboard": self.typing_keyboard, "song_ticks": self.project.song_len(), "song_secs": loopcraft_audio::song_secs(&self.project, f64::from(self.project.song_len())), "pattern_ticks": self.project.pattern_len(self.pattern)},
            "options": self.options(),
            "controllers": &self.controllers,
            "view": &self.view,
            "file": {"path": &self.path, "dirty": self.dirty, "can_undo": self.can_undo(), "can_redo": self.can_redo(), "revision": self.revision},
            "meters": peaks,
            "monitor": {"load": load.average, "peak": load.peak, "memory_mb": memory_mb(), "dropouts": load.dropouts(), "voices": voices},
            "jobs": self.jobs(),
            "perform": perform::inspect(self, &lanes),
        })
    }
}

/// The memory the app holds (its resident set) in MB, where the standard library can read it:
/// Linux and Android (`/proc/self/status`). `None` elsewhere: those ask for a system call, which
/// takes `unsafe` code or another dependency.
pub fn memory_mb() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let kb: f64 = status.lines().find_map(|line| line.strip_prefix("VmRSS:"))?.trim().trim_end_matches("kB").trim().parse().ok()?;
    Some(kb / 1024.0)
}

#[cfg(test)]
mod bench;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_audioedit;
#[cfg(test)]
mod tests_extras;
#[cfg(test)]
mod tests_jobs;
#[cfg(test)]
mod tests_realtime;

#[cfg(all(test, unix))]
mod bundle_link_tests {
    use super::*;

    /// A bundle whose library is a link to a file outside the read grants is not readable under them, while the
    /// same bundle with its library inside the grants is.
    #[test]
    fn a_bundle_link_outside_the_grants_is_refused() {
        let dir = std::env::temp_dir().join(format!("loopcraft-bundle-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let grant = dir.join("grant");
        let bundle = grant.join("Kit.vst3");
        let outside = dir.join("outside.so");
        std::fs::create_dir_all(bundle.join("Contents")).unwrap();
        std::fs::write(&outside, b"library").unwrap();
        let roots = || craft_mcp::roots::Roots::required(std::slice::from_ref(&grant), std::slice::from_ref(&grant)).unwrap();
        let inside = bundle.join("Contents").join("kit.so");
        std::fs::write(&inside, b"library").unwrap();
        assert!(!unreadable_path(&roots(), &bundle.to_string_lossy()), "a bundle with its own library is readable");
        std::fs::remove_file(&inside).unwrap();
        std::os::unix::fs::symlink(&outside, &inside).unwrap();
        assert!(unreadable_path(&roots(), &bundle.to_string_lossy()), "a link to the library outside the grants is refused");
        // A folder inside the bundle that links to a folder inside the grants is walked: a link in that folder to
        // outside the grants is refused too.
        std::fs::remove_file(&inside).unwrap();
        let shared = grant.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        std::os::unix::fs::symlink(&outside, shared.join("kit.so")).unwrap();
        std::os::unix::fs::symlink(&shared, bundle.join("Contents").join("MacOS")).unwrap();
        assert!(unreadable_path(&roots(), &bundle.to_string_lossy()), "a nested link under a linked folder is refused");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod heard_plugin_tests {
    use super::*;
    use loopcraft_project::Hosted;

    /// A relative plugin path is settled once, where its project comes in: the project keeps the file it names, and a
    /// renderer hears the same file, with grants or without them (the grants decide what may be read, not the path).
    #[test]
    fn a_relative_plugin_path_is_settled_where_the_project_comes_in() {
        let cwd = std::env::current_dir().unwrap();
        let settled = cwd.join("Cargo.toml").to_string_lossy().into_owned();
        for read in [Some(craft_mcp::roots::Roots::required(std::slice::from_ref(&cwd), std::slice::from_ref(&cwd)).unwrap()), None] {
            let mut s = Session { read_roots: read, ..Default::default() };
            let mut project = (*s.project).clone();
            let hosted = Hosted { path: "Cargo.toml".into(), id: "synth".into(), name: "SYNTH".into(), uid: 3, ..Hosted::default() };
            project.channels[0].plugin = loopcraft_project::Plugin::of_hosted(hosted, true);
            s.replace_project(project, Some(cwd.join("song.loopproj").to_string_lossy().into_owned())).unwrap();
            assert_eq!(s.project.hosted().next().map(|h| h.path.clone()), Some(settled.clone()), "the project keeps the settled file");
            assert_eq!(s.heard_project().hosted().next().map(|h| h.path.clone()), Some(settled.clone()), "a renderer hears that file");
        }
    }

    /// A plugin the grants refused stays out of the renderers' copy after a sync, also when a later command runs
    /// without the grants (an automatic desktop command): the denial is remembered for the session.
    #[test]
    fn a_denied_plugin_stays_out_after_the_grants_are_gone() {
        let dir = std::env::temp_dir().join(format!("loopcraft-denied-plugin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let grant = dir.join("grant");
        std::fs::create_dir_all(&grant).unwrap();
        let roots = craft_mcp::roots::Roots::required(std::slice::from_ref(&grant), std::slice::from_ref(&grant)).unwrap();
        let mut s = Session::default().with_read_roots(roots);
        let outside = dir.join("elsewhere.clap");
        std::fs::write(&outside, b"plugin").unwrap();
        let hosted = Hosted { path: outside.to_string_lossy().into(), id: "synth".into(), name: "SYNTH".into(), uid: 5, ..Hosted::default() };
        s.edit().channels[0].plugin = loopcraft_project::Plugin::of_hosted(hosted, true);
        s.sync();
        assert_eq!(s.heard_project().hosted().count(), 0, "denied while the grants are there");
        s.read_roots = None;
        assert_eq!(s.heard_project().hosted().count(), 0, "still denied when a command runs without the grants");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A denial recorded while the renderer still plays the instance outlives the play: a copy it plays stays, and once it
    /// stops, an unconfined hearing does not load the file the confined session refused.
    #[test]
    fn a_denial_recorded_while_a_plugin_plays_outlives_the_play() {
        let dir = std::env::temp_dir().join(format!("loopcraft-denial-plays-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let grant = dir.join("grant");
        std::fs::create_dir_all(&grant).unwrap();
        let roots = craft_mcp::roots::Roots::required(std::slice::from_ref(&grant), std::slice::from_ref(&grant)).unwrap();
        let mut s = Session::default().with_read_roots(roots);
        let outside = dir.join("elsewhere.clap");
        std::fs::write(&outside, b"plugin").unwrap();
        let hosted = Hosted { path: outside.to_string_lossy().into(), id: "synth".into(), name: "SYNTH".into(), uid: 6, ..Hosted::default() };
        s.edit().channels[0].plugin = loopcraft_project::Plugin::of_hosted(hosted, true);
        s.remember_denied_hosts();
        assert!(s.denied_hosts.contains(&6), "the confined session records the denial while the instance is in the project");
        let installed = s.project.channels[0].plugin.clone();
        s.read_roots = None;
        let mut playing = installed.clone();
        s.heard_plugin(&mut playing, &|_: &loopcraft_project::Plugin| true);
        assert!(playing.hosted.is_some(), "a copy the renderer still plays is not taken out");
        let mut stopped = installed;
        s.heard_plugin(&mut stopped, &|_: &loopcraft_project::Plugin| false);
        assert!(stopped.hosted.is_none(), "once it stops, an unconfined hearing does not load the refused file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An offline render hears a plugin by the same settled file the renderers load.
    #[test]
    fn an_offline_render_hears_a_plugin_by_its_settled_path() {
        let cwd = std::env::current_dir().unwrap();
        let roots = craft_mcp::roots::Roots::required(std::slice::from_ref(&cwd), std::slice::from_ref(&cwd)).unwrap();
        let mut s = Session::default().with_read_roots(roots);
        let mut project = (*s.project).clone();
        let hosted = Hosted { path: "Cargo.toml".into(), id: "synth".into(), name: "SYNTH".into(), uid: 4, ..Hosted::default() };
        project.channels[0].plugin = loopcraft_project::Plugin::of_hosted(hosted, true);
        s.replace_project(project, Some(cwd.join("song.loopproj").to_string_lossy().into_owned())).unwrap();
        let heard = s.hearable(&s.project);
        assert_eq!(heard.hosted().next().map(|h| h.path.clone()), Some(cwd.join("Cargo.toml").to_string_lossy().into_owned()));
    }

    /// A bare project file name (no folder) settles a relative plugin path onto the working folder, never onto an empty
    /// base that would leave the path relative.
    #[test]
    fn a_bare_project_name_settles_onto_the_working_folder() {
        let cwd = std::env::current_dir().unwrap();
        let mut s = Session::default();
        let mut project = (*s.project).clone();
        let hosted = Hosted { path: "Cargo.toml".into(), id: "synth".into(), name: "SYNTH".into(), uid: 5, ..Hosted::default() };
        project.channels[0].plugin = loopcraft_project::Plugin::of_hosted(hosted, true);
        s.replace_project(project, Some("song.loopproj".into())).unwrap();
        let expected = cwd.join("Cargo.toml").to_string_lossy().into_owned();
        assert_eq!(s.project.hosted().next().map(|h| h.path.clone()), Some(expected), "settled onto the working folder");
    }

    /// A denial belongs to the project it was made in: a desktop project replacement (no grants) that brings the same
    /// plugin instance does not inherit it, because `replace_project` clears the denials.
    #[test]
    fn a_denial_does_not_survive_a_project_replacement() {
        let dir = std::env::temp_dir().join(format!("loopcraft-denial-replaced-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (grant, elsewhere) = (dir.join("grant"), dir.join("elsewhere"));
        std::fs::create_dir_all(&grant).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let file = elsewhere.join("synth.clap");
        std::fs::write(&file, b"plugin").unwrap();
        let roots = craft_mcp::roots::Roots::required(std::slice::from_ref(&grant), std::slice::from_ref(&grant)).unwrap();
        let mut s = Session::default().with_read_roots(roots);
        let hosted = Hosted { path: file.to_string_lossy().into(), id: "synth".into(), name: "SYNTH".into(), uid: 9, ..Hosted::default() };
        s.edit().channels[0].plugin = loopcraft_project::Plugin::of_hosted(hosted, true);
        s.sync();
        assert_eq!(s.heard_project().hosted().count(), 0, "denied under the grants");
        s.read_roots = None;
        let project = (*s.project).clone();
        s.replace_project(project, None).unwrap();
        assert_eq!(s.heard_project().hosted().count(), 1, "the denial ended with the project it was made in");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A project file the confined grants do not cover stays unread for this session: a later load that is not
    /// confined (a take's commit, say) reports it as refused rather than reading it.
    #[test]
    fn a_file_outside_the_grants_is_not_read_by_a_later_unconfined_load() {
        let dir = std::env::temp_dir().join(format!("loopcraft-denied-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let grant = dir.join("grant");
        std::fs::create_dir_all(&grant).unwrap();
        let roots = craft_mcp::roots::Roots::required(std::slice::from_ref(&grant), std::slice::from_ref(&grant)).unwrap();
        let mut s = Session::default().with_read_roots(roots);
        let outside = dir.join("elsewhere.wav").to_string_lossy().into_owned();
        let sampler = s.execute("channel.add", &json!({"kind": "sampler", "sample": outside}));
        assert!(sampler.is_ok(), "{sampler:?}");
        s.read_roots = None;
        let problems = s.load_samples();
        assert!(problems.iter().any(|p| p.starts_with(&outside) && p.contains("file grants")), "{problems:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A plugin denied for the grants it lacked is not denied for a later project that brings it again under grants
    /// that cover it: the denial lasts only while the plugin is in the project.
    #[test]
    fn a_denial_ends_with_the_plugin_it_was_for() {
        let dir = std::env::temp_dir().join(format!("loopcraft-denial-ends-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (grant, elsewhere) = (dir.join("grant"), dir.join("elsewhere"));
        std::fs::create_dir_all(&grant).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let file = elsewhere.join("synth.clap");
        std::fs::write(&file, b"plugin").unwrap();
        let roots = craft_mcp::roots::Roots::required(std::slice::from_ref(&grant), std::slice::from_ref(&grant)).unwrap();
        let mut s = Session::default().with_read_roots(roots);
        let hosted = Hosted { path: file.to_string_lossy().into(), id: "synth".into(), name: "SYNTH".into(), uid: 6, ..Hosted::default() };
        s.edit().channels[0].plugin = loopcraft_project::Plugin::of_hosted(hosted.clone(), true);
        s.sync();
        assert_eq!(s.heard_project().hosted().count(), 0, "denied while the grants do not cover it");
        s.edit().channels[0].plugin.hosted = None;
        s.sync();
        let widened = craft_mcp::roots::Roots::required(std::slice::from_ref(&elsewhere), std::slice::from_ref(&elsewhere)).unwrap();
        s.read_roots = Some(widened);
        s.edit().channels[0].plugin = loopcraft_project::Plugin::of_hosted(hosted, true);
        s.sync();
        assert_eq!(s.heard_project().hosted().count(), 1, "the grants cover it now, and it is not a denial any more");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A denied sample is read once the grants in force cover it: the denial is re-checked against them before it is kept.
    #[test]
    fn a_denied_file_is_read_once_a_grant_covers_it() {
        let dir = std::env::temp_dir().join(format!("loopcraft-denied-file-lifted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let grant = dir.join("grant");
        std::fs::create_dir_all(&grant).unwrap();
        let roots = |folder: &std::path::Path| {
            craft_mcp::roots::Roots::required(std::slice::from_ref(&folder.to_path_buf()), std::slice::from_ref(&folder.to_path_buf())).unwrap()
        };
        let mut s = Session::default().with_read_roots(roots(&grant));
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let file = elsewhere.join("cue.wav");
        std::fs::write(&file, b"RIFF").unwrap();
        let outside = file.to_string_lossy().into_owned();
        let _ = s.execute("channel.add", &json!({"kind": "sampler", "sample": outside}));
        assert!(s.load_samples().iter().any(|p| p.starts_with(&outside) && p.contains("file grants")), "denied under the first grants");
        s.read_roots = Some(roots(&dir));
        let problems = s.load_samples();
        assert!(!problems.iter().any(|p| p.contains("file grants")), "a grant that covers the file lifts the denial: {problems:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Stand-in installed plugins for the engine's unit tests, which share one loader: `knobs` lists Cutoff (3) and a Meter
/// automation cannot drive (8); `silent` lists none. Their default, 1 of 0..4, is half way along their own 0..1.
#[cfg(test)]
pub(crate) mod test_plugins {
    use loopcraft_audio::hosted::{self, Loader, Note, Param, Transport};
    use loopcraft_project::Hosted;

    pub(crate) struct Stand(bool);
    impl hosted::Plugin for Stand {
        /// Passes the audio through unchanged: the stand-in does no sound.
        fn process(&mut self, _: &[Note], _: &Transport, _: &mut [f32], _: &mut [f32]) {}
        /// The stand-in's parameters: two when it is loaded with them, none when it is not.
        fn params(&self) -> Vec<Param> {
            let param =
                |id, name: &str, automatable| Param { id, name: name.into(), min: 0.0, max: 4.0, default: 1.0, normal_default: 0.5, steps: 0, automatable };
            if self.0 { vec![param(3, "Cutoff", true), param(8, "Meter", false)] } else { Vec::new() }
        }
    }

    /// The plugin paths the stand-in loader was asked for, in order. Tests check which path a load really used.
    static LOADED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    /// The paths the stand-in loader has been asked to load so far.
    pub(crate) fn loaded() -> Vec<String> {
        LOADED.lock().map(|paths| paths.clone()).unwrap_or_default()
    }

    struct Loads;
    impl Loader for Loads {
        /// Loads the stand-in for the known test plugin ids, and fails any other. A path that is not absolute is refused, so
        /// a load that never settled its path fails here.
        fn load(&self, entry: &Hosted, _: &[u8], _: f32, _: usize) -> std::result::Result<Box<dyn hosted::Plugin>, String> {
            if !std::path::Path::new(&entry.path).is_absolute() {
                return Err(format!("unsettled plugin path {}", entry.path));
            }
            if let Ok(mut paths) = LOADED.lock() {
                paths.push(entry.path.clone());
            }
            // Only these: every other plugin of the engine's tests still fails to load.
            match entry.id.as_str() {
                "knobs" => Ok(Box::new(Stand(true))),
                "silent" => Ok(Box::new(Stand(false))),
                other => Err(format!("no plugin {other}")),
            }
        }
    }

    /// Installs the stand-in loader for this test binary. The loader is set once per process, so every test that loads
    /// a plugin installs this one.
    pub(crate) fn install() {
        let _ = hosted::set_loader(Box::new(Loads));
    }
}
