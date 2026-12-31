//! What a refused command gives back. [`Session::run`] takes a [`Rollback`] before a command runs and puts the state
//! back with [`Rollback::restore`] when the command is refused. The project, the selection, the history and the
//! playhead are restored beside it by `run` itself; everything else a command may change is listed here, in one place,
//! so that no path can leave one of them changed (see the table in the handoff for each field).

use crate::{Session, View, controllers::Switches, recopts::RecordOptions};

/// The session state a command may change, as it was before the command ran.
pub(crate) struct Rollback {
    /// Windows, layout, theme, and the arrange state (the armed track, the picks of the pattern step).
    view: View,
    /// The record options as they were, not as the saved preferences hold them: a live-only option survives a
    /// refused change of another.
    record: RecordOptions,
    /// The Options-menu switches (controllers) as they were.
    switches: Switches,
    metronome: bool,
    typing_keyboard: bool,
    song_mode: bool,
    /// The loop the user set (a marker-defined loop is the project's, and comes back with the project).
    loop_range: Option<(u32, u32)>,
    /// Record armed (the take start).
    live_armed: bool,
    /// The mixer tracks selected together.
    together: Vec<usize>,
    /// Counters the commands and the history step move; they go back with the state they count.
    mixer_edits: u64,
    track_edits: u64,
    stepped: usize,
    /// The gesture a command may continue.
    last_drag: Option<String>,
    monitor_insert: Option<(i32, u64)>,
    metronome_insert: Option<(i32, u64)>,
    /// The plugins and files the grants of a confined session refused, as they stood: a refused replacement of the
    /// project must not clear them.
    denied_hosts: std::collections::BTreeSet<u64>,
    denied_files: std::collections::BTreeSet<String>,
    /// The file the project was opened from or saved to: a replacement sets it, so a refused one puts it back.
    path: Option<String>,
}

impl Rollback {
    /// The state a command is about to change, as it is now.
    pub(crate) fn take(s: &Session) -> Self {
        Self {
            view: s.view.clone(),
            record: s.record,
            switches: s.controllers.switches,
            metronome: s.metronome,
            typing_keyboard: s.typing_keyboard,
            song_mode: s.song_mode,
            loop_range: s.loop_range,
            live_armed: s.live.armed,
            together: s.together.clone(),
            mixer_edits: s.mixer_edits,
            track_edits: s.track_edits,
            stepped: s.scripts.stepped,
            last_drag: s.last_drag.clone(),
            monitor_insert: s.monitor_insert,
            metronome_insert: s.metronome_insert,
            denied_hosts: s.denied_hosts.clone(),
            denied_files: s.denied_files.clone(),
            path: s.path.clone(),
        }
    }

    /// Puts every field back. The caller syncs the renderer afterwards.
    pub(crate) fn restore(self, s: &mut Session) {
        s.view = self.view;
        s.record = self.record;
        s.controllers.switches = self.switches;
        s.metronome = self.metronome;
        s.typing_keyboard = self.typing_keyboard;
        s.song_mode = self.song_mode;
        s.loop_range = self.loop_range;
        s.live.armed = self.live_armed;
        s.together = self.together;
        s.mixer_edits = self.mixer_edits;
        s.track_edits = self.track_edits;
        s.scripts.stepped = self.stepped;
        s.last_drag = self.last_drag;
        s.monitor_insert = self.monitor_insert;
        s.metronome_insert = self.metronome_insert;
        s.denied_hosts = self.denied_hosts;
        s.denied_files = self.denied_files;
        s.path = self.path;
    }
}
