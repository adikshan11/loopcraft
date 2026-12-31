//! What a refused command gives back. [`Session::run`] takes a [`Rollback`] before a command runs and puts the state
//! back with [`Rollback::restore`] when the command is refused. The project, the selection, the history and the
//! playhead are restored beside it by `run` itself; everything else a command may change is listed here, in one place,
//! so that no path can leave one of them changed (see the table in the handoff for each field).

use crate::{
    Session, View,
    controllers::{Controllers, Switches},
    recopts::{Live, RecordOptions},
};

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
    /// The sample edits open in the editor: a refused command may have committed or closed them, so they come back.
    work: Option<crate::audiochain::Work>,
    /// The live state and the controllers, kept only by a command that replaces the project: `replace_project` resets
    /// both (the links, the retained channels, the patterns followed, the automation pass).
    replacing: Option<(Live, Controllers)>,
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
            work: s.editing.work.clone(),
            replacing: None,
        }
    }

    /// Also keeps the live state and the controllers, for a command that replaces the project.
    pub(crate) fn for_replacement(mut self, s: &Session) -> Self {
        self.replacing = Some((s.live.clone(), s.controllers.clone()));
        self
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
        s.editing.work = self.work;
        if let Some((live, controllers)) = self.replacing {
            s.live = live;
            s.controllers = controllers;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refused command gives back the sample edits it let go of: a script that commits or closes the editor and then
    /// fails keeps the edits it had, not an empty editor.
    #[test]
    fn a_refused_command_gives_back_the_sample_edits_it_closed() {
        let mut s = Session::default();
        let base = std::sync::Arc::new(loopcraft_dsp::AudioBuffer::default());
        s.editing.work = Some(crate::audiochain::Work::new(1, 0, "sample.wav".into(), base, 1 << 20));
        let rolled = Rollback::take(&s);
        s.editing.work = None;
        rolled.restore(&mut s);
        assert_eq!(s.editing.work.as_ref().map(|w| w.file.as_str()), Some("sample.wav"), "the open edits are back");
    }
    use craft_mcp::roots::Roots;

    /// A refused replacement puts back what replacing the project reset in the controllers and the live state.
    #[test]
    fn a_refused_replacement_gives_back_the_links_it_reset() {
        crate::scope::isolate();
        let mut s = Session::default();
        s.controllers.linking = Some((1, 2));
        let rolled = Rollback::take(&s).for_replacement(&s);
        s.controllers.forget();
        s.live.retain_channels(&[]);
        s.live.follow_patterns(&|_| None);
        crate::autoedit::forget(&mut s);
        crate::midiio::forget_places(&mut s);
        assert_eq!(s.controllers.linking, None, "the replacement resets the link");
        rolled.restore(&mut s);
        assert_eq!(s.controllers.linking, Some((1, 2)), "the refused replacement gives the link back");
    }

    /// Every command that tries to replace the project, run with no parameters in a confined session with no folders and a
    /// take open, is refused, and the project stays the one it was. The guard is in `replace_project`, so no command can
    /// be missed by a list of them. (A command that replaces only with some parameter is not run here.)
    #[test]
    fn every_command_that_replaces_the_project_is_refused_while_a_take_is_open() {
        crate::scope::isolate();
        let none: &[std::path::PathBuf] = &[];
        let mut attempted = Vec::new();
        for command in crate::COMMANDS.iter() {
            let mut s = Session {
                read_roots: Some(Roots::new(none, none).unwrap()),
                write_roots: Some(Roots::new(none, none).unwrap()),
                take_open: true,
                ..Session::default()
            };
            let before = s.project.clone();
            let result = s.execute(command.id, &serde_json::json!({}));
            let tried = crate::REPLACERS.with(|r| std::mem::take(&mut *r.borrow_mut()));
            if !tried.is_empty() {
                assert!(result.is_err(), "{} replaces the project while a take is open", command.id);
                assert!(std::sync::Arc::ptr_eq(&s.project, &before), "{} changed the project it was refused", command.id);
                attempted.extend(tried);
            }
        }
        assert!(attempted.iter().any(|id| id == "file.new"), "the sweep reaches a replacing command: {attempted:?}");
    }
}
