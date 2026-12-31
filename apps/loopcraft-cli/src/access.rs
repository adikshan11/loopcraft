//! Check explicit file requests before either the local session or the UI bridge sees them.
use craft_mcp::roots::{Access, Roots};
use loopcraft_automation::Backend;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Parameter names treated as filesystem paths when checking commands against automation roots.
const FILE_KEYS: &[&str] =
    &["path", "sample", "soundfont", "folder", "out", "file", "dir", "output", "backup_folder", "plugin_folders", "add", "recent_projects"];

/// Wraps a control backend so every request is checked and normalized against automation roots.
pub(crate) struct Scoped {
    pub(crate) backend: Box<dyn Backend>,
    pub(crate) roots: Roots,
    /// The read roots as they were given, made absolute: a path may name one through a link.
    pub(crate) read: Vec<PathBuf>,
    /// The write roots as they were given, made absolute: forwarded to the app with engine calls.
    pub(crate) write: Vec<PathBuf>,
}

/// Converts a list of absolute root directories into JSON strings, rejecting non-Unicode entries.
fn root_strings(roots: &[PathBuf], kind: &str) -> Result<Value, String> {
    let list: Option<Vec<&str>> = roots.iter().map(|root| root.to_str()).collect();
    list.map(|items| json!(items)).ok_or_else(|| format!("A {kind} root that is not valid Unicode cannot be sent to the running app."))
}

impl Backend for Scoped {
    /// Checks `request` against automation roots, normalizes relative paths, and forwards engine
    /// calls through `engine.executeWithin` with both read and write roots.
    fn call(&mut self, method: &str, request: &Value) -> Result<Value, String> {
        let (id, params) = match method {
            "engine.execute" => (request["command"].as_str().unwrap_or_default(), &request["params"]),
            _ => (method, request),
        };
        if id == "script.run" {
            return Err("Use the headless server for scripts. The running app cannot check each nested command against the bridge's file grants.".into());
        }
        // The bridge adds its grants to the request, so the request must be an object (and so must
        // its params, which the check reads): anything else is refused here, not at an index.
        if method == "engine.execute" && (!request.is_object() || !(params.is_object() || params.is_null())) {
            return Err("engine.execute needs an object request whose params are an object".into());
        }
        let normalized = check_and_normalize(&self.roots, id, params)?;
        if method == "engine.execute" {
            let mut held = request.clone();
            held["params"] = normalized;
            held["read_roots"] = root_strings(&self.read, "read")?;
            held["write_roots"] = root_strings(&self.write, "write")?;
            return self.backend.call("engine.executeConfined", &held);
        }
        self.backend.call(method, &normalized)
    }
}

/// Checks `params` for command `id` against `roots` and answers the checked parameters, which the command runs with
/// (its relative paths resolved; the rest unchanged).
pub(crate) fn check(roots: &Roots, id: &str, params: &Value) -> Result<Value, String> {
    check_and_normalize(roots, id, params)
}

/// Checks a path string against `roots` for `access` and returns its resolved Unicode form.
fn check_path_str(roots: &Roots, raw: &str, access: Access) -> Result<String, String> {
    let resolved = roots.check(Path::new(raw), access).map_err(|e| e.to_string())?;
    resolved.to_str().map(str::to_string).ok_or_else(|| format!("{} is not valid Unicode", resolved.display()))
}

/// Checks a write path, and when either the raw path or the resolved path has no extension, also
/// checks that form with `added_ext` appended.
fn check_write_with_ext(roots: &Roots, raw: &str, added_ext: Option<&str>) -> Result<String, String> {
    let resolved = check_path_str(roots, raw, Access::Write)?;
    refuse_write_folder(roots, &resolved)?;
    let Some(ext) = added_ext else {
        return Ok(resolved);
    };
    // Headless mode writes to the raw path with the extension appended, so check that path too.
    let resolved = if Path::new(raw).extension().is_none() { check_path_str(roots, &format!("{raw}.{ext}"), Access::Write)? } else { resolved };
    // The bridge forwards the resolved path; if a link dropped the extension, check that form too.
    let resolved = if Path::new(&resolved).extension().is_none() { check_path_str(roots, &format!("{resolved}.{ext}"), Access::Write)? } else { resolved };
    // The path that is forwarded is the one an engine command writes: the folder check runs on it too, since
    // the extended form can resolve to a folder through a link.
    refuse_write_folder(roots, &resolved)?;
    // The engine appends the extension to a name that has none. A name that still has none once its link is
    // followed would get one that was never checked, so it is refused rather than written.
    if Path::new(&resolved).extension().is_none() {
        return Err(format!("{resolved} resolves to a name with no extension, which the engine would extend without a check"));
    }
    Ok(resolved)
}

/// Refuses a write folder itself as a file to write: a staged copy of a write beside it would be outside the grant.
fn refuse_write_folder(roots: &Roots, resolved: &str) -> Result<(), String> {
    if roots.write().iter().any(|root| root.as_path() == Path::new(resolved)) {
        return Err(format!("{resolved} is a write folder itself, not a file to write"));
    }
    Ok(())
}

/// Whether the command's `path` is a folder it writes into: an export whose effective split is not `single`
/// and whose format is not MIDI (MIDI is one file). The engine takes the format and split from the parameters
/// first and the command's own default after them, so the same is done here. `file.exportStems` defaults to
/// channels; the other exports default to a single file. `file.exportData` always writes a folder.
fn writes_into_folder(id: &str, params: &Value) -> bool {
    if id == "file.exportData" {
        return true;
    }
    if !id.starts_with("file.export") || id == "file.exportMidi" {
        return false;
    }
    let text = |key: &str| params.get(key).filter(|v| !v.is_null()).and_then(Value::as_str);
    let format = text("format").unwrap_or(match id {
        "file.exportFlac" => "flac",
        "file.exportMp3" => "mp3",
        "file.exportOgg" => "ogg",
        _ => "wav",
    });
    if format.eq_ignore_ascii_case("midi") {
        return false;
    }
    let default = if id == "file.exportStems" { "channels" } else { "single" };
    text("split").unwrap_or(default) != "single"
}

/// Checks the destination of an export. The export replaces a link it is named and keeps the file the
/// link points at, so the destination is the link's own name in its checked folder: forwarding the
/// file behind it would overwrite that file, and its extension would choose the format. Any other
/// path is checked as [`check_write_with_ext`] checks it.
fn check_export_path(roots: &Roots, raw: &str, added_ext: Option<&str>) -> Result<String, String> {
    // A write folder itself is not a file to write: its own answer comes before its parent is looked at.
    if check_path_str(roots, raw, Access::Write).is_ok_and(|resolved| roots.write().iter().any(|root| root.as_path() == Path::new(&resolved))) {
        return check_write_with_ext(roots, raw, added_ext);
    }
    let path = Path::new(raw);
    // A bare file name is in the working directory, as the export writes it there.
    let folder = match path.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder,
        Some(_) if path.file_name().is_some() => Path::new("."),
        _ => return check_write_with_ext(roots, raw, added_ext),
    };
    let Some(name) = path.file_name() else {
        return check_write_with_ext(roots, raw, added_ext);
    };
    // The folder is checked before the name is looked at: nothing outside the grants is probed.
    let folder = check_path_str(roots, &folder.to_string_lossy(), Access::Write)?;
    let joined = Path::new(&folder).join(name);
    if !std::fs::symlink_metadata(&joined).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return check_write_with_ext(roots, raw, added_ext);
    }
    // A link is written through by some writers, so the file it points to must be inside the grants too.
    check_path_str(roots, &joined.to_string_lossy(), Access::Write)?;
    joined.to_str().map(str::to_string).ok_or_else(|| format!("{} is not valid Unicode", joined.display()))
}

/// Returns the extension an engine command appends when a write path omits one.
fn added_extension(id: &str) -> Option<&'static str> {
    match id {
        "file.save" | "file.saveAs" => Some(loopcraft_engine::PROJECT_EXTENSION),
        "channel.saveState" => Some(loopcraft_engine::CHANNEL_STATE_EXTENSION),
        "mixer.saveState" => Some(loopcraft_engine::MIXER_STATE_EXTENSION),
        "file.exportZip" => Some("zip"),
        _ => None,
    }
}

/// Finds the first key in `FILE_KEYS` anywhere in `value`, skipping authorized top-level keys.
fn unexpected_file_key(value: &Value, allowed_top: &[&str], top_level: bool) -> Option<&'static str> {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if let Some(&file_key) = FILE_KEYS.iter().find(|&&fk| fk == k.as_str())
                    && !(top_level && allowed_top.contains(&file_key))
                {
                    return Some(file_key);
                }
                if let Some(found) = unexpected_file_key(v, allowed_top, false) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(|item| unexpected_file_key(item, allowed_top, false)),
        _ => None,
    }
}

/// Returns the expected top-level path key and access mode for standard single-path commands.
fn standard_path_access(id: &str) -> Option<(&'static str, Access)> {
    match id {
        "file.export" | "file.exportFlac" | "file.exportMp3" | "file.exportOgg" | "file.exportStems" | "file.exportMidi" | "file.exportData"
        | "file.exportZip" | "channel.saveState" | "mixer.saveState" => Some(("path", Access::Write)),
        "file.open" | "file.openZip" | "file.midiInfo" | "file.importSample" | "record.import" | "channel.sample" | "channel.loadState" | "mixer.loadState"
        | "pads.load" | "pads.fromFolder" | "browser.addFolder" | "browser.list" | "browser.preview" | "browser.favorite" | "plugin.addFolder"
        | "script.run" | "script.check" => Some(("path", Access::Read)),
        "channel.add" => Some(("sample", Access::Read)),
        _ => None,
    }
}

/// Checks `params` for command `id` against `roots` and returns a copy with every checked path
/// replaced by the resolved absolute path.
pub(crate) fn check_and_normalize(roots: &Roots, id: &str, params: &Value) -> Result<Value, String> {
    if matches!(
        id,
        "file.saveNewVersion"
            | "file.revert"
            | "file.saveAsTemplate"
            | "file.recover"
            | "file.discardRecovery"
            | "file.backups"
            | "file.restoreBackup"
            | "preset.save"
            | "preset.delete"
            | "preset.rename"
            | "script.save"
            | "script.list"
    ) || (id.starts_with("script.") && params.get("name").is_some_and(|v| !v.is_null()))
    {
        return Err(format!("{id} uses implicit paths outside the agent's file grants"));
    }

    // This lists the user's template folder, which no grant covers. `preset.list` is not refused here:
    // the engine lists the user's presets only when the read roots include their folder.
    if id == "file.templates" {
        return Err(format!("{id} lists folders outside the agent's file grants"));
    }
    // A template by name is read from the user's folder first, where a starter of the same name is
    // shadowed by it: an agent gets only the two built-in templates, which no folder can replace.
    if id == "file.newFromTemplate" {
        // The engine reads `own` as a flag (true, false, 1, 0, "true", "false"): one it reads as true, or
        // one it cannot read, is refused here, so no spelling reaches the user's template folder.
        let own = match params.get("own") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(Value::Number(n)) => n.as_f64() != Some(0.0),
            Some(Value::String(text)) => text.parse().unwrap_or(true),
            Some(_) => true,
        };
        let name = match params.get("template") {
            None => "empty",
            Some(Value::String(name)) => name.as_str(),
            Some(_) => "",
        };
        if own || !(matches!(name, "basic" | "empty") || loopcraft_engine::templates::starts_confined(name)) {
            return Err("An agent can start only the built-in 'basic' or 'empty' project, or a built-in starter that does not record; the user's templates are outside its grants.".into());
        }
    }

    // These commands only match stored strings and never open the parameter as a filesystem path.
    if matches!(id, "browser.removeFolder" | "plugin.addInstalled") {
        return Ok(params.clone());
    }

    let mut out = params.clone();
    let allowed_top: &[&str] = match id {
        "file.save" | "file.saveAs" => {
            let Some(raw) = params.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                return Err("An agent must specify a destination inside its write root.".into());
            };
            let checked = check_write_with_ext(roots, raw, added_extension(id))?;
            if let Some(obj) = out.as_object_mut() {
                obj.insert("path".into(), json!(checked));
            }
            &["path"]
        }
        "ui.screenshot" => {
            if let Some(val) = params.get("path").filter(|v| !v.is_null()) {
                let raw = val.as_str().ok_or("'path' must be a string")?;
                let checked = check_path_str(roots, raw, Access::Write)?;
                if let Some(obj) = out.as_object_mut() {
                    obj.insert("path".into(), json!(checked));
                }
            }
            &["path"]
        }
        "audio.batch" => {
            let (Some(folder), Some(dest)) =
                (params.get("folder").and_then(Value::as_str).filter(|s| !s.is_empty()), params.get("out").and_then(Value::as_str).filter(|s| !s.is_empty()))
            else {
                return Err("Specify both the input folder and the output folder for a batch.".into());
            };
            let checked_folder = check_path_str(roots, folder, Access::Read)?;
            let checked_out = check_path_str(roots, dest, Access::Write)?;
            if let Some(obj) = out.as_object_mut() {
                obj.insert("folder".into(), json!(checked_folder));
                obj.insert("out".into(), json!(checked_out));
            }
            &["folder", "out"]
        }
        "mixer.effect" => {
            if let Some(val) = params.get("sample").filter(|v| !v.is_null()) {
                let raw = val.as_str().ok_or("'sample' must be a string")?;
                if !raw.is_empty() {
                    let checked = check_path_str(roots, raw, Access::Read)?;
                    if let Some(obj) = out.as_object_mut() {
                        obj.insert("sample".into(), json!(checked));
                    }
                }
            }
            &["sample"]
        }
        "file.importMidi" | "view.midiImport" => {
            if let Some(val) = params.get("path").filter(|v| !v.is_null()) {
                let raw = val.as_str().ok_or("'path' must be a string")?;
                let checked = check_path_str(roots, raw, Access::Read)?;
                if let Some(obj) = out.as_object_mut() {
                    obj.insert("path".into(), json!(checked));
                }
            }
            if let Some(val) = params.get("soundfont").filter(|v| !v.is_null()) {
                let raw = val.as_str().ok_or("'soundfont' must be a string")?;
                if !raw.is_empty() {
                    let checked = check_path_str(roots, raw, Access::Read)?;
                    if let Some(obj) = out.as_object_mut() {
                        obj.insert("soundfont".into(), json!(checked));
                    }
                }
            }
            &["path", "soundfont"]
        }
        "options.set" => {
            if params.get("recent_projects").is_some() {
                return Err("options.set cannot modify recent_projects under automation roots".into());
            }
            if let Some(val) = params.get("backup_folder").filter(|v| !v.is_null()) {
                let raw = val.as_str().ok_or("'backup_folder' must be a string")?;
                if !raw.is_empty() {
                    let checked = check_path_str(roots, raw, Access::Write)?;
                    if let Some(obj) = out.as_object_mut() {
                        obj.insert("backup_folder".into(), json!(checked));
                    }
                }
            }
            if let Some(val) = params.get("plugin_folders").filter(|v| !v.is_null()) {
                let list = val.as_array().ok_or("'plugin_folders' must be an array of folder paths")?;
                let mut checked_list = Vec::with_capacity(list.len());
                for item in list {
                    let raw = item.as_str().ok_or("'plugin_folders' entries must be strings")?;
                    if raw.is_empty() {
                        checked_list.push(json!(""));
                    } else {
                        checked_list.push(json!(check_path_str(roots, raw, Access::Read)?));
                    }
                }
                if let Some(obj) = out.as_object_mut() {
                    obj.insert("plugin_folders".into(), Value::Array(checked_list));
                }
            }
            &["backup_folder", "plugin_folders"]
        }
        "plugin.folders" => {
            if let Some(val) = params.get("add").filter(|v| !v.is_null()) {
                let raw = val.as_str().ok_or("'add' must be a string")?.trim();
                if !raw.is_empty() {
                    let checked = check_path_str(roots, raw, Access::Read)?;
                    if let Some(obj) = out.as_object_mut() {
                        obj.insert("add".into(), json!(checked));
                    }
                }
            }
            &["add"]
        }
        _ => match standard_path_access(id) {
            Some((key, access)) => {
                if let Some(val) = params.get(key).filter(|v| !v.is_null()) {
                    let raw = val.as_str().ok_or_else(|| format!("'{key}' must be a string"))?;
                    // The engine stores a plugin folder trimmed, so the path checked here is the trimmed one.
                    let raw = if id == "plugin.addFolder" { raw.trim() } else { raw };
                    let checked = match access {
                        Access::Write if writes_into_folder(id, params) => check_path_str(roots, raw, Access::Write)?,
                        Access::Write if id.starts_with("file.export") => check_export_path(roots, raw, added_extension(id))?,
                        Access::Write => check_write_with_ext(roots, raw, added_extension(id))?,
                        Access::Read => {
                            let resolved = check_path_str(roots, raw, Access::Read)?;
                            // Preserve a `.zip` symlink name so `file.open` still dispatches to `open_zip`
                            // (which re-checks `read_roots` and `write_roots` on the target before unpacking).
                            if id == "file.open"
                                && Path::new(raw).extension().is_some_and(|e| e.eq_ignore_ascii_case("zip"))
                                && !Path::new(&resolved).extension().is_some_and(|e| e.eq_ignore_ascii_case("zip"))
                            {
                                let abs = std::path::absolute(Path::new(raw)).map_err(|e| e.to_string())?;
                                abs.to_str().map(str::to_string).ok_or_else(|| format!("{} is not valid Unicode", abs.display()))?
                            } else {
                                resolved
                            }
                        }
                    };
                    if let Some(obj) = out.as_object_mut() {
                        obj.insert(key.into(), json!(checked));
                    }
                }
                match key {
                    "path" => &["path"],
                    "sample" => &["sample"],
                    _ => &[],
                }
            }
            None => &[],
        },
    };

    if let Some(file_key) = unexpected_file_key(params, allowed_top, true) {
        return Err(format!("{id} names a file parameter '{file_key}' that is not allowed under automation roots"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use loopcraft_automation::Headless;
    use loopcraft_engine::Session;

    /// Generates a minimal silent 16-bit mono WAV fixture for sample tests.
    fn tiny_wav() -> Vec<u8> {
        let mut wav = b"RIFF".to_vec();
        wav.extend(236u32.to_le_bytes());
        wav.extend(b"WAVEfmt ");
        for n in [16u32, 0x0001_0001, 44_100, 88_200, 0x0010_0002] {
            wav.extend(n.to_le_bytes());
        }
        wav.extend(b"data");
        wav.extend(200u32.to_le_bytes());
        wav.resize(244, 0);
        wav
    }

    /// Creates isolated `read`, `write` and `other` temp directories with `Roots`.
    fn temp_roots(tag: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf, Roots) {
        let dir = std::env::temp_dir().join(format!("loopcraft-cli-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (read, write, other) = (dir.join("read"), dir.join("write"), dir.join("other"));
        for d in [&read, &write, &other] {
            std::fs::create_dir_all(d).unwrap();
        }
        let roots = Roots::required(std::slice::from_ref(&read), std::slice::from_ref(&write)).unwrap();
        (dir, read, write, other, roots)
    }

    /// Verifies that a recording backend captures normalized requests sent through `Scoped`.
    struct RecordingBackend {
        calls: std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>>,
    }

    impl Backend for RecordingBackend {
        /// Records the forwarded method and params and returns an empty JSON object.
        fn call(&mut self, method: &str, params: &Value) -> Result<Value, String> {
            self.calls.lock().unwrap().push((method.to_string(), params.clone()));
            Ok(json!({}))
        }
    }

    /// A headless settings change stores the paths the grants resolve, not the ones the request named: the command
    /// runs on the checked parameters, so a folder reached through a link is stored as its target.
    #[cfg(unix)]
    #[test]
    fn headless_settings_store_the_checked_paths() {
        let (dir, read, _write, _other, roots) = temp_roots("headless-settings");
        // The preferences the setting saves go to the test's own folder, never the user's.
        loopcraft_engine::autosave::set_data_dir(dir.join("data"));
        let real = read.join("kit");
        std::fs::create_dir_all(&real).unwrap();
        let link = read.join("kit-link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let guard = roots.clone();
        let mut s = Session::default()
            .with_read_roots(roots.clone())
            .with_write_roots(roots.clone())
            .with_command_guard(move |id, params| check(&guard, id, params).map_err(loopcraft_engine::Error::BadParam));
        s.execute("options.set", &json!({"plugin_folders": [link]})).unwrap();
        let target = std::fs::canonicalize(&real).unwrap();
        let stored = json!(loopcraft_engine::prefs::stored());
        assert_eq!(stored["plugin_folders"], json!([target.to_str().unwrap()]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Verifies that named presets are held to the read roots in both bridged and headless modes.
    #[test]
    fn a_preset_is_held_to_the_read_roots() {
        loopcraft_engine::scope::isolate();
        let dir = std::env::temp_dir().join(format!("loopcraft-cli-{}-preset-grants", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (read, other) = (dir.join("read"), dir.join("other"));
        std::fs::create_dir_all(&read).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        loopcraft_engine::autosave::set_data_dir(read.join("data"));
        let wav = tiny_wav();
        std::fs::write(read.join("a.wav"), &wav).unwrap();
        let mut session = Session::default();
        for (name, sample) in [("Near", read.join("a.wav")), ("Far", other.join("a.wav")), ("Shared", other.join("a.wav"))] {
            session.execute("channel.add", &json!({"kind": "sampler", "sample": sample})).unwrap();
            session.execute("preset.save", &json!({"name": name})).unwrap();
        }
        session.execute("mixer.addEffect", &json!({"insert": 1, "kind": "reverb"})).unwrap();
        for name in ["Mine", "Shared"] {
            session.execute("preset.save", &json!({"insert": 1, "slot": 0, "name": name})).unwrap();
        }
        let grants = |folder: &PathBuf| Roots::required(std::slice::from_ref(folder), std::slice::from_ref(folder)).unwrap();
        // The running app has no grants of its own: the bridge's go with what it is asked.
        let bridge = |folder: &PathBuf| {
            let mut app = Session::default();
            app.execute("channel.add", &json!({"kind": "sampler", "sample": read.join("a.wav")})).unwrap();
            Scoped { backend: Box::new(Headless(app)), roots: grants(folder), read: vec![folder.clone()], write: vec![folder.clone()] }
        };
        let run = |backend: &mut Scoped, command: &str, params: Value| backend.call("engine.execute", &json!({"command": command, "params": params}));
        let (mut near, mut elsewhere) = (bridge(&read), bridge(&other));

        for (command, key) in [("channel.add", "preset"), ("preset.apply", "name")] {
            run(&mut near, command, json!({key: "near"})).unwrap();
            let refused = run(&mut near, command, json!({key: "Far"})).unwrap_err();
            assert!(refused.contains("outside"), "{command}, its sample: {refused}");
        }
        // The sampler's preset of the same name plays a file outside; only the reverb's is loaded.
        run(&mut near, "mixer.addEffect", json!({"insert": 1, "kind": "reverb", "preset": "Shared"})).unwrap();
        run(&mut near, "preset.apply", json!({"insert": 1, "slot": 0, "name": "Shared"})).unwrap();
        for (command, params) in [
            ("mixer.addEffect", json!({"insert": 1, "kind": "reverb", "preset": "Mine"})),
            ("audio.op", json!({"op": "effect", "kind": "reverb", "preset": "Mine"})),
            ("audio.apply", json!({"op": "effect", "kind": "reverb", "preset": "Mine"})),
        ] {
            // A preset whose file the grants do not cover is answered as one that does not exist, the same
            // answer an absent name gets, so the refusal does not reveal that the file is there.
            let refused = run(&mut elsewhere, command, params).unwrap_err();
            assert!(refused.contains("within the agent's file grants"), "{command}, the preset file: {refused}");
        }
        run(&mut elsewhere, "mixer.addEffect", json!({"insert": 1, "kind": "delay", "preset": "Slapback"})).unwrap();

        // A missing name is not answered with the presets there are: the folder is not listed for a bridged request.
        let missing = run(&mut near, "preset.apply", json!({"insert": 1, "slot": 0, "name": "Nowhere"})).unwrap_err();
        assert!(!missing.contains("it has:") && !missing.contains("Mine"), "a bridged lookup lists nothing: {missing}");
        // A headless session holds the same commands to its own grants.
        let mut headless = Session::default().with_read_roots(grants(&other)).with_write_roots(grants(&other));
        assert!(headless.execute("mixer.addEffect", &json!({"insert": 1, "kind": "reverb", "preset": "Mine"})).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Verifies zip package open checks write roots only when sample extraction is needed (both
    /// `file.openZip` and `file.open`), and `file.exportZip` checks `.zip` after appending it.
    #[test]
    fn zip_open_and_export_check_final_paths_and_unpack_folder() {
        let (dir, read, write, other, roots) = temp_roots("zip-checks");
        let zip_in_read = read.join("pack.zip");
        // access::check allows reading zips inside read root; package::open_zip defers the write
        // check until sample extraction is needed (tested end-to-end below).
        assert!(check(&roots, "file.openZip", &json!({"path": zip_in_read})).is_ok());
        assert!(check(&roots, "file.open", &json!({"path": zip_in_read})).is_ok());
        assert!(check(&roots, "file.openZip", &json!({"path": other.join("pack.zip")})).is_err());
        assert!(check(&roots, "file.open", &json!({"path": read.join("song.loopproj")})).is_ok());
        // Passing the write root itself to file.exportZip would append .zip to create a sibling.
        let sibling = check(&roots, "file.exportZip", &json!({"path": write})).unwrap_err();
        assert!(sibling.contains("write folder itself"), "{sibling}");
        assert!(check(&roots, "file.exportZip", &json!({"path": write.join("bundle")})).is_ok());
        // Passing write root itself to file.save would append .loopproj to create a sibling.
        assert!(check(&roots, "file.save", &json!({"path": write})).is_err());
        assert!(check(&roots, "channel.saveState", &json!({"path": write})).is_err());
        assert!(check(&roots, "mixer.saveState", &json!({"path": write})).is_err());
        // A symlink whose name carries an extension but resolves to the write root must also fail.
        #[cfg(unix)]
        {
            let alias = write.join("alias.loopproj");
            std::os::unix::fs::symlink(&write, &alias).unwrap();
            assert!(check(&roots, "file.save", &json!({"path": alias})).is_err());
            assert!(check(&roots, "file.saveAs", &json!({"path": alias})).is_err());
            assert!(check(&roots, "channel.saveState", &json!({"path": alias})).is_err());
            assert!(check(&roots, "mixer.saveState", &json!({"path": alias})).is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Verifies `options.set` (`backup_folder`, `plugin_folders`, `recent_projects`), `plugin.folders`,
    /// `file.restoreBackup` and `audio.batch` empty/missing folders are confined.
    #[test]
    fn settings_batch_and_backup_commands_are_confined() {
        let (dir, read, write, other, roots) = temp_roots("settings-batch");
        assert!(check(&roots, "options.set", &json!({"recent_projects": [other.join("x.loopproj")]})).is_err());
        assert!(check(&roots, "options.set", &json!({"backup_folder": other})).is_err());
        assert!(check(&roots, "options.set", &json!({"backup_folder": ""})).is_ok());
        assert!(check(&roots, "options.set", &json!({"backup_folder": write})).is_ok());
        assert!(check(&roots, "options.set", &json!({"plugin_folders": [other]})).is_err());
        assert!(check(&roots, "options.set", &json!({"plugin_folders": [read]})).is_ok());
        assert!(check(&roots, "plugin.folders", &json!({"add": other})).is_err());
        assert!(check(&roots, "plugin.folders", &json!({"add": read})).is_ok());
        assert!(check(&roots, "plugin.folders", &json!({"remove": other})).is_ok());
        assert!(check(&roots, "file.restoreBackup", &json!({"name": "x 2026-01-01 00-00-00.loopproj"})).is_err());
        assert!(check(&roots, "file.discardRecovery", &json!({})).is_err());
        assert!(check(&roots, "preset.delete", &json!({"kind": "triple-osc", "name": "Mine"})).is_err());
        assert!(check(&roots, "preset.rename", &json!({"kind": "triple-osc", "from": "Mine", "name": "New"})).is_err());
        assert!(check(&roots, "script.check", &json!({"name": "macro"})).is_err());
        assert!(check(&roots, "script.stop", &json!({"name": "macro"})).is_err());
        // audio.batch requires non-empty folder and out.
        for bad in [
            json!({}),
            json!({"folder": read}),
            json!({"folder": read, "out": ""}),
            json!({"folder": "", "out": write}),
            json!({"folder": read, "out": read}),
            json!({"folder": other, "out": write}),
        ] {
            assert!(check(&roots, "audio.batch", &bad).is_err(), "{bad}");
        }
        assert!(check(&roots, "audio.batch", &json!({"folder": read, "out": write})).is_ok());
        // browser.search is allowed because engine filters entries to read roots.
        assert!(check(&roots, "browser.search", &json!({"query": "kick"})).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Verifies supported file commands stay allowed under valid roots, including empty impulse
    /// clear, `browser.removeFolder`, and `plugin.addInstalled` structured selectors.
    #[test]
    fn supported_commands_remain_allowed_and_unknown_file_keys_fail_closed() {
        let (dir, read, write, other, roots) = temp_roots("supported");
        let wav = read.join("kick.wav");
        let mid = read.join("song.mid");
        let sf2 = read.join("bank.sf2");
        assert!(check(&roots, "browser.removeFolder", &json!({"path": other})).is_ok());
        assert!(check(&roots, "plugin.addInstalled", &json!({"plugin": {"format": "clap", "path": other.join("p.clap"), "id": "x"}})).is_ok());
        assert!(check(&roots, "mixer.effect", &json!({"insert": 1, "slot": 0, "sample": ""})).is_ok());
        assert!(check(&roots, "mixer.effect", &json!({"insert": 1, "slot": 0, "sample": wav})).is_ok());
        assert!(check(&roots, "mixer.effect", &json!({"insert": 1, "slot": 0, "sample": other.join("ir.wav")})).is_err());
        assert!(check(&roots, "record.import", &json!({"path": wav})).is_ok());
        assert!(check(&roots, "record.import", &json!({"path": other.join("take.wav")})).is_err());
        assert!(check(&roots, "view.midiImport", &json!({"path": mid, "soundfont": ""})).is_ok());
        assert!(check(&roots, "view.midiImport", &json!({"path": mid, "soundfont": sf2})).is_ok());
        assert!(check(&roots, "view.midiImport", &json!({"path": mid, "soundfont": other.join("bad.sf2")})).is_err());
        assert!(check(&roots, "browser.favorite", &json!({"path": wav})).is_ok());
        assert!(check(&roots, "browser.favorite", &json!({"path": other.join("x.wav")})).is_err());
        assert!(check(&roots, "browser.favorite", &json!({"item": "browser.plugin.reverb"})).is_ok());
        // Unknown command with top-level or nested file key fails closed.
        assert!(check(&roots, "future.command", &json!({"path": write.join("x")})).is_err());
        assert!(check(&roots, "transport.play", &json!({"nested": {"output": write.join("x")}})).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Verifies that `Scoped` normalizes relative paths to absolute and forwards both `read_roots`
    /// and `write_roots` via `engine.executeWithin`.
    #[test]
    fn scoped_bridge_normalizes_relative_paths_and_forwards_both_roots() {
        let (dir, read, write, _other, roots) = temp_roots("bridge-norm");
        let prev = std::env::current_dir().unwrap();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut scoped =
            Scoped { backend: Box::new(RecordingBackend { calls: captured.clone() }), roots, read: vec![read.clone()], write: vec![write.clone()] };
        std::env::set_current_dir(&write).unwrap();
        let shot_res = scoped.call("ui.screenshot", &json!({"path": "shot.png"}));
        let exec_res = scoped.call("engine.execute", &json!({"command": "file.save", "params": {"path": "song"}}));
        std::env::set_current_dir(prev).unwrap();
        shot_res.unwrap();
        exec_res.unwrap();
        let calls = captured.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "ui.screenshot");
        let shot_path = Path::new(calls[0].1["path"].as_str().unwrap());
        assert!(shot_path.is_absolute() && shot_path.ends_with("shot.png"), "{shot_path:?}");
        assert_eq!(calls[1].0, "engine.executeConfined");
        let save_path = Path::new(calls[1].1["params"]["path"].as_str().unwrap());
        assert!(save_path.is_absolute() && save_path.ends_with("song.loopproj"), "{save_path:?}");
        assert_eq!(calls[1].1["read_roots"], json!([read.to_str().unwrap()]));
        assert_eq!(calls[1].1["write_roots"], json!([write.to_str().unwrap()]));
        // Released before the next call: the backend locks the same mutex.
        drop(calls);
        #[cfg(unix)]
        {
            let target = read.join("payload");
            std::fs::write(&target, b"PK").unwrap();
            let link = read.join("alias.zip");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            scoped.call("engine.execute", &json!({"command": "file.open", "params": {"path": link}})).unwrap();
            let calls = captured.lock().unwrap();
            let forwarded = calls.last().unwrap().1["params"]["path"].as_str().unwrap();
            assert!(Path::new(forwarded).extension().is_some_and(|e| e.eq_ignore_ascii_case("zip")), "{forwarded}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Verifies every registered engine command mentioning a file parameter key is covered by
    /// `access::check` without falling through to the unknown-key refusal.
    #[test]
    fn command_table_covers_every_file_command() {
        let (dir, read, write, _other, roots) = temp_roots("inventory");
        let p_read = read.join("fixture.wav");
        let p_write = write.join("fixture.wav");
        let mut misses = Vec::new();
        for cmd in loopcraft_engine::COMMANDS.iter() {
            let mut top_level = String::new();
            let mut depth = 0usize;
            for ch in cmd.params.chars() {
                match ch {
                    '(' => depth += 1,
                    ')' => depth = depth.saturating_sub(1),
                    _ if depth == 0 => top_level.push(ch),
                    _ => {}
                }
            }
            let tokens: std::collections::BTreeSet<&str> = top_level.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).collect();
            let mentions_path = tokens.iter().any(|t| matches!(*t, "path" | "sample" | "soundfont" | "folder" | "out"));
            if !mentions_path {
                continue;
            }
            // Commands whose prose names "folder" or "sample" without taking a file path parameter.
            if matches!(
                cmd.id,
                "audio.edit"
                    | "audio.envelope"
                    | "audio.marker"
                    | "audio.markersToPads"
                    | "audio.markersToSlicer"
                    | "audio.preview"
                    | "audio.revert"
                    | "audio.commit"
                    | "audio.op"
                    | "audio.apply"
            ) {
                continue;
            }
            if matches!(
                cmd.id,
                "file.saveNewVersion"
                    | "file.revert"
                    | "file.saveAsTemplate"
                    | "file.recover"
                    | "file.discardRecovery"
                    | "file.backups"
                    | "file.restoreBackup"
                    | "preset.save"
                    | "preset.delete"
                    | "preset.rename"
                    | "script.save"
                    | "script.list"
            ) {
                continue;
            }
            let sample = match cmd.id {
                "audio.batch" => json!({"folder": read, "out": write}),
                "plugin.addInstalled" => json!({"plugin": {"format": "clap", "path": p_read, "id": "id"}}),
                "mixer.effect" => json!({"sample": p_read}),
                "channel.add" => json!({"sample": p_read}),
                _ if matches!(standard_path_access(cmd.id), Some(("path", Access::Write))) || matches!(cmd.id, "file.save" | "file.saveAs") => {
                    json!({"path": p_write})
                }
                "file.openZip" => continue, // covered separately with write-root check
                _ => json!({"path": p_read}),
            };
            if let Err(e) = check(&roots, cmd.id, &sample) {
                misses.push(format!("{} ({}): {e}", cmd.id, cmd.params));
            }
        }
        assert!(misses.is_empty(), "uncovered commands:\n{}", misses.join("\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Verifies headless confinement closes `file.recent`, `file.open` on `.zip`, `file.exportZip`,
    /// A padded plugin folder is checked as the engine stores it (trimmed): a padded path outside the
    /// read grants is refused, where the untrimmed spelling would have read as a relative one.
    #[test]
    fn a_padded_plugin_folder_is_checked_as_stored() {
        let (dir, read, _write, other, roots) = temp_roots("padded-plugin");
        assert!(check(&roots, "plugin.addFolder", &json!({"path": format!("  {}", read.to_string_lossy())})).is_ok());
        assert!(check(&roots, "plugin.addFolder", &json!({"path": format!("  {}", other.to_string_lossy())})).is_err(), "outside the grants once trimmed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Listing the user's templates and by-name template reads that reach the user's own folders are
    /// refused for an agent: those folders are not inside any grant. `preset.list` passes here; the
    /// engine lists the user's presets only when the read roots include their folder.
    #[test]
    fn user_template_and_preset_folders_are_not_listed_or_read_by_an_agent() {
        let (dir, _read, write, _other, roots) = temp_roots("user-folders");
        assert!(check(&roots, "file.save", &json!({"path": write.to_string_lossy()})).is_err(), "a write folder is not a file to write");
        assert!(check(&roots, "file.templates", &json!({})).is_err());
        assert!(check(&roots, "preset.list", &json!({"kind": "fm"})).is_ok());
        assert!(check(&roots, "file.newFromTemplate", &json!({"template": "recording-session"})).is_err());
        assert!(check(&roots, "file.newFromTemplate", &json!({"template": "basic"})).is_ok());
        assert!(check(&roots, "file.newFromTemplate", &json!({"template": "empty"})).is_ok());
        assert!(check(&roots, "file.newFromTemplate", &json!({"template": "synth-sketch"})).is_ok(), "a starter that does not record is built in");
        assert!(check(&roots, "file.newFromTemplate", &json!({"own": 0, "template": "basic"})).is_ok(), "own 0 is false, as the engine reads it");
        assert!(check(&roots, "file.newFromTemplate", &json!({"own": "0", "template": "basic"})).is_err(), "own \"0\" is no flag the docs name: refused");
        assert!(check(&roots, "file.newFromTemplate", &json!({"own": true, "template": "basic"})).is_err());
        // The same choice spelled as the engine reads it (1, "true"), and a template that is not a name.
        assert!(check(&roots, "file.newFromTemplate", &json!({"own": 1, "template": "basic"})).is_err());
        assert!(check(&roots, "file.newFromTemplate", &json!({"own": "true", "template": "basic"})).is_err());
        assert!(check(&roots, "file.newFromTemplate", &json!({"template": ["basic"]})).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An export to a link names the link in its folder, not the file behind it: the engine replaces the
    /// link and keeps the file, so the file behind must not be what is checked and forwarded.
    #[cfg(unix)]
    #[test]
    fn an_export_to_a_link_names_the_link_not_its_target() {
        let (dir, _read, write, _other, roots) = temp_roots("export-link");
        let target = write.join("kept.wav");
        std::fs::write(&target, b"kept").unwrap();
        let link = write.join("out.mp3");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let checked = check_and_normalize(&roots, "file.export", &json!({"path": link.to_string_lossy()})).unwrap();
        let path = checked["path"].as_str().unwrap();
        assert!(path.ends_with("/out.mp3") && !path.contains("kept.wav"), "{path}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A link out of the grants is refused for every export that writes through it: the file it points to is
    /// where the bytes would go, so that file must be inside the write roots too.
    #[cfg(unix)]
    #[test]
    fn an_export_through_a_link_to_outside_the_grants_is_refused() {
        let (dir, _read, write, other, roots) = temp_roots("export-link-out");
        let target = other.join("elsewhere.wav");
        std::fs::write(&target, b"kept").unwrap();
        let link = write.join("out.mid");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        for id in ["file.export", "file.exportMidi"] {
            assert!(check_and_normalize(&roots, id, &json!({"path": link.to_string_lossy()})).is_err(), "{id}");
        }
        assert_eq!(std::fs::read(&target).unwrap(), b"kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file export writes the path it is given: the engine adds no extension to a single file (the format comes
    /// from `format`, or from the extension the path has). So the name checked is the name written. A name that is
    /// itself a link to the write folder is refused for each format, as a write folder is not a file to write.
    #[test]
    #[cfg(unix)]
    fn a_file_export_name_linked_to_the_write_folder_is_refused_for_each_format() {
        let (dir, _read, write, _other, roots) = temp_roots("final-folder-link");
        for (name, format) in [("out.wav", "wav"), ("out.mid", "midi"), ("out.flac", "flac"), ("out.mp3", "mp3"), ("out.ogg", "ogg")] {
            let link = write.join(name);
            std::os::unix::fs::symlink(&write, &link).unwrap();
            let raw = link.to_string_lossy().to_string();
            assert!(check(&roots, "file.export", &json!({"path": raw, "format": format})).is_err(), "{name} as {format}");
            std::fs::remove_file(&link).unwrap();
        }
        // The same stem with no link is a file name in the write folder, written as given.
        assert!(check(&roots, "file.export", &json!({"path": write.join("out").to_string_lossy(), "format": "wav"})).is_ok());
        assert!(write.is_dir(), "the write folder is kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A folder export may name the write root itself: stems, data and split exports write into that
    /// folder. A file export to the same path is still refused, as a write folder is not a file.
    #[test]
    fn a_folder_export_may_name_the_write_root_itself() {
        let (dir, _read, write, _other, roots) = temp_roots("folder-exports");
        let folder = write.to_string_lossy().to_string();
        assert!(check(&roots, "file.exportStems", &json!({"path": folder})).is_ok());
        assert!(check(&roots, "file.exportData", &json!({"path": folder})).is_ok());
        assert!(check(&roots, "file.export", &json!({"path": folder, "split": "tracks"})).is_ok());
        assert!(check(&roots, "file.export", &json!({"path": folder})).is_err(), "a single file is not the folder");
        assert!(check(&roots, "file.export", &json!({"path": folder, "split": "single"})).is_err());
        // The effective split and format decide: a split MP3 export is a folder, a stems export split as a
        // single file is a file, and a MIDI file is one file whatever its split says.
        assert!(check(&roots, "file.exportMp3", &json!({"path": folder, "split": "channels"})).is_ok());
        assert!(check(&roots, "file.exportStems", &json!({"path": folder, "split": "single"})).is_err(), "a single file is not the folder");
        assert!(check(&roots, "file.export", &json!({"path": folder, "format": "midi", "split": "tracks"})).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A bridged engine request that is not an object, or whose params are not one, is refused
    /// with an error and never reaches the app: it must not panic while the bridge adds its grants.
    #[test]
    fn bridged_engine_requests_that_are_not_objects_are_refused_not_panicked() {
        let (dir, read, write, _other, roots) = temp_roots("bridge-shape");
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut scoped =
            Scoped { backend: Box::new(RecordingBackend { calls: captured.clone() }), roots, read: vec![read.clone()], write: vec![write.clone()] };
        for request in [json!([1, 2]), json!("file.save"), json!(3), json!(true), json!(null)] {
            assert!(scoped.call("engine.execute", &request).is_err(), "{request} must be refused");
        }
        for params in [json!([1]), json!("song"), json!(4)] {
            assert!(scoped.call("engine.execute", &json!({"command": "file.save", "params": params})).is_err(), "{params} must be refused");
        }
        assert!(captured.lock().unwrap().is_empty(), "no refused request reaches the app");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `file.exportData`, project-relative writes, `browser.search`, and `audio.batch` symlinks.
    #[test]
    fn headless_session_closes_indirect_reads_and_writes() {
        loopcraft_engine::scope::isolate();
        let (dir, read, write, other, roots) = temp_roots("headless-gaps");
        loopcraft_engine::autosave::set_data_dir(dir.join("data"));
        let wav = tiny_wav();
        let in_wav = read.join("in.wav");
        let out_wav = other.join("secret.wav");
        std::fs::write(&in_wav, &wav).unwrap();
        std::fs::write(&out_wav, &wav).unwrap();

        // 1. file.recent refuses out-of-root stored path without touching current project.
        let outside_proj = other.join("private.loopproj");
        let mut setup = Session::default();
        setup.execute("transport.tempo", &json!({"bpm": 177})).unwrap();
        setup.execute("file.save", &json!({"path": outside_proj})).unwrap();
        setup.execute("options.set", &json!({"recent_projects": [outside_proj]})).unwrap();
        let mut s = Session::default().with_read_roots(roots.clone()).with_write_roots(roots.clone());
        let before = s.project.tempo;
        assert!(s.execute("file.recent", &json!({"index": 0})).is_err());
        assert_eq!(s.project.tempo, before);

        // 2. file.open on a .zip package in read-only root refuses unpacking into read root when it
        // has samples, while a synth-only package (no samples to unpack) opens without write access.
        let blank_project = serde_json::to_vec(&*Session::default().project).unwrap();
        let synth_pkg = read.join("synth_only.zip");
        let synth_zip = loopcraft_audiofile::zip::write(&[("project.loopproj".to_string(), blank_project)]).unwrap();
        std::fs::write(&synth_pkg, &synth_zip).unwrap();
        s.execute("file.open", &json!({"path": synth_pkg})).unwrap();
        let mut with_sample = Session::default();
        with_sample.execute("channel.add", &json!({"kind": "sampler", "sample": "samples/a.wav"})).unwrap();
        let sample_project = serde_json::to_vec(&*with_sample.project).unwrap();
        let zip_bytes =
            loopcraft_audiofile::zip::write(&[("project.loopproj".to_string(), sample_project), ("samples/a.wav".to_string(), wav.clone())]).unwrap();
        let pkg = read.join("pack.zip");
        std::fs::write(&pkg, &zip_bytes).unwrap();
        assert!(s.execute("file.open", &json!({"path": pkg})).is_err());
        assert!(!read.join("pack_unpacked").exists());

        // 3. file.exportZip and file.exportData do not leak out-of-root sample bytes.
        let mut ref_setup = Session::default();
        ref_setup.execute("channel.add", &json!({"kind": "sampler", "sample": out_wav})).unwrap();
        let proj_path = read.join("ref.loopproj");
        ref_setup.execute("file.save", &json!({"path": proj_path})).unwrap();
        s.execute("file.open", &json!({"path": proj_path})).unwrap();
        let zip_out = write.join("bundle");
        let zipped = s.execute("file.exportZip", &json!({"path": zip_out})).unwrap();
        assert_eq!(zipped["samples"], 0, "{zipped}");
        assert!(zipped["warnings"].as_array().is_some_and(|w| !w.is_empty()), "{zipped}");
        let data_out = write.join("data");
        let exported = s.execute("file.exportData", &json!({"path": data_out})).unwrap();
        assert_eq!(exported["copied"], json!([]));
        assert_eq!(exported["missing"].as_array().unwrap().len(), 1);

        // 4. Project-relative writes refuse writing beside a read-root project (sync and background).
        s.execute("pattern.add", &json!({})).unwrap();
        s.execute("channel.add", &json!({"kind": "triple-osc"})).unwrap();
        s.execute("channel.step", &json!({"step": 0})).unwrap();
        assert!(s.execute("pattern.render", &json!({})).is_err());
        assert!(!read.join("recordings").exists());
        // Verify engine.executeConfined refuses missing write_roots and retains them for background jobs.
        let mut app = Session::default();
        assert!(app.control("engine.executeConfined", &json!({"command": "transport.stop", "params": {}, "read_roots": [read]})).unwrap().is_err());
        app.execute("file.open", &json!({"path": proj_path})).unwrap();
        app.execute("pattern.add", &json!({})).unwrap();
        app.execute("channel.add", &json!({"kind": "triple-osc"})).unwrap();
        app.execute("channel.step", &json!({"step": 0})).unwrap();
        let submitted = app
            .control(
                "engine.executeConfined",
                &json!({
                    "command": "pattern.render",
                    "params": {"background": true},
                    "read_roots": [read],
                    "write_roots": [write],
                }),
            )
            .unwrap()
            .unwrap();
        assert!(submitted["job"].is_u64(), "{submitted}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !app.jobs().is_empty() && std::time::Instant::now() < deadline {
            app.poll_jobs();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!read.join("recordings").exists(), "background render wrote into read-only root");
        let jobs = app.control("engine.execute", &json!({"command": "job.list", "params": {}})).unwrap().unwrap();
        let finished = jobs["finished"].as_array().unwrap();
        assert!(finished.iter().any(|j| j["result"]["Err"].is_string()), "expected background refusal: {jobs}");

        // 4b. Disjoint read/write roots allow pattern.render on a project saved in the write root.
        let mut ws = Session::default().with_read_roots(roots.clone()).with_write_roots(roots.clone());
        ws.execute("pattern.add", &json!({})).unwrap();
        ws.execute("channel.add", &json!({"kind": "triple-osc"})).unwrap();
        ws.execute("channel.step", &json!({"step": 0})).unwrap();
        let write_proj = write.join("writable.loopproj");
        ws.execute("file.save", &json!({"path": write_proj})).unwrap();
        let rendered = ws.execute("pattern.render", &json!({})).unwrap();
        assert!(rendered["path"].as_str().is_some_and(|p| Path::new(p).is_file()), "{rendered}");

        // 4c. Confined audio capture commands refuse to arm/start when recordings is outside write roots.
        assert!(s.execute("tools.recordAudio", &json!({})).is_err());
        assert!(s.execute("options.recordAudio", &json!({"on": true})).is_err());
        let mut armed_app = Session::default();
        armed_app.execute("file.open", &json!({"path": proj_path})).unwrap();
        armed_app.execute("options.recordAudio", &json!({"on": true})).unwrap();
        assert!(
            armed_app
                .control(
                    "engine.executeConfined",
                    &json!({"command": "transport.record", "params": {"on": true}, "read_roots": [read], "write_roots": [write]})
                )
                .unwrap()
                .is_err()
        );
        armed_app.execute("transport.record", &json!({"on": true, "play": false})).unwrap();
        assert!(
            armed_app
                .control("engine.executeConfined", &json!({"command": "transport.play", "params": {}, "read_roots": [read], "write_roots": [write]}))
                .unwrap()
                .is_err()
        );

        // 4d. Stored view.midiImport dialog path outside read roots is refused when path is omitted.
        let mut midi_bytes = b"MThd\0\0\0\x06\0\x00\0\x01\x00\x60MTrk\0\0\0\x0c\0\x90\x3c\x64\x60\x80\x3c\x00\0\xff\x2f\0".to_vec();
        let outside_mid = other.join("secret.mid");
        std::fs::write(&outside_mid, &midi_bytes).unwrap();
        midi_bytes.clear();
        let mut midi_app = Session::default();
        midi_app.execute("view.midiImport", &json!({"path": outside_mid})).unwrap();
        assert!(
            midi_app
                .control("engine.executeConfined", &json!({"command": "view.midiImport", "params": {}, "read_roots": [read], "write_roots": [write]}))
                .unwrap()
                .is_err()
        );

        // 5. browser.search returns only entries inside read roots, including when a library folder
        // contains a read root as a subfolder.
        let mut lib_setup = Session::default();
        lib_setup.execute("browser.addFolder", &json!({"path": read})).unwrap();
        lib_setup.execute("browser.addFolder", &json!({"path": other})).unwrap();
        std::fs::write(read.join("needle_in.wav"), &wav).unwrap();
        std::fs::write(other.join("needle_out.wav"), &wav).unwrap();
        let found = s.execute("browser.search", &json!({"query": "needle"})).unwrap();
        let names: Vec<_> = found["matches"].as_array().unwrap().iter().filter_map(|m| m["name"].as_str()).collect();
        assert_eq!(names, vec!["needle_in.wav"], "{found}");
        let nested = other.join("allowed_sub");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("needle_nested.wav"), &wav).unwrap();
        let sub_roots = Roots::required(std::slice::from_ref(&nested), std::slice::from_ref(&write)).unwrap();
        let mut sub_s = Session::default().with_read_roots(sub_roots.clone()).with_write_roots(sub_roots);
        let nested_found = sub_s.execute("browser.search", &json!({"query": "needle"})).unwrap();
        let nested_names: Vec<_> = nested_found["matches"].as_array().unwrap().iter().filter_map(|m| m["name"].as_str()).collect();
        assert_eq!(nested_names, vec!["needle_nested.wav"], "{nested_found}");
        // Verify nearest-first ordering when permitted roots lie at different depths under a library folder.
        let deep = other.join("a").join("b");
        let shallow = other.join("c");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir_all(&shallow).unwrap();
        std::fs::write(deep.join("depth_deep.wav"), &wav).unwrap();
        std::fs::write(shallow.join("depth_shallow.wav"), &wav).unwrap();
        let ordered_roots = Roots::required(&[deep, shallow], std::slice::from_ref(&write)).unwrap();
        let mut ordered_s = Session::default().with_read_roots(ordered_roots.clone()).with_write_roots(ordered_roots);
        let first = ordered_s.execute("browser.search", &json!({"query": "depth_", "limit": 1})).unwrap();
        let first_name = first["matches"][0]["name"].as_str().unwrap();
        assert_eq!(first_name, "depth_shallow.wav", "{first}");

        // 6. audio.batch never lists a symlinked input that points outside the read grants, and a dangling
        // symlink at an output name counts as taken: the file takes the next free name inside the write root.
        #[cfg(unix)]
        {
            let batch_in = read.join("batch_in");
            let batch_out = write.join("batch_out");
            std::fs::create_dir_all(&batch_in).unwrap();
            std::fs::create_dir_all(&batch_out).unwrap();
            std::fs::write(batch_in.join("real.wav"), &wav).unwrap();
            std::os::unix::fs::symlink(&out_wav, batch_in.join("evil.wav")).unwrap();
            let dangling_target = other.join("pwned.wav");
            std::os::unix::fs::symlink(&dangling_target, batch_out.join("real.wav")).unwrap();
            let done = s.execute("audio.batch", &json!({"folder": batch_in, "out": batch_out, "ops": ["reverse"]})).unwrap();
            assert_eq!(done["files"].as_array().unwrap().len(), 1, "{done}");
            // The link to outside the grants is not probed, so it is not even a skipped entry.
            assert_eq!(done["skipped"].as_array().unwrap().len(), 0, "{done}");
            let written = done["files"][0].as_str().unwrap();
            assert!(written.starts_with(batch_out.to_str().unwrap()) && written.ends_with("real 2.wav"), "{done}");
            assert!(!dangling_target.exists(), "dangling symlink was written through");
        }

        // 7. file.exportData skips dangling symlink targets.
        #[cfg(unix)]
        {
            let mut in_setup = Session::default();
            in_setup.execute("channel.add", &json!({"kind": "sampler", "sample": in_wav})).unwrap();
            let in_proj_path = read.join("in_proj.loopproj");
            in_setup.execute("file.save", &json!({"path": in_proj_path})).unwrap();
            s.execute("file.open", &json!({"path": in_proj_path})).unwrap();
            let data_links = write.join("data_links");
            std::fs::create_dir_all(&data_links).unwrap();
            let target = other.join("overwritten.wav");
            std::os::unix::fs::symlink(&target, data_links.join("in.wav")).unwrap();
            let exported = s.execute("file.exportData", &json!({"path": data_links})).unwrap();
            assert_eq!(exported["copied"].as_array().unwrap().len(), 1, "{exported}");
            assert!(!target.exists(), "exportData wrote through dangling symlink");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
