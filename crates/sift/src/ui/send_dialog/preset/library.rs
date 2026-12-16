//! Opt-in snapshots, never source paths. Read only when explicitly browsing,
//! editing or reviewing a saved preset. The current profile owns one file.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use sift_backend::{EntityPath, NamespaceId};
use sift_core::AppConfig;
use sift_core::send_preset::Preset;

use super::SendDialog;

const MAX_LIBRARY: usize = 256 * 1024;
const INVALID: &str = "Could not read saved presets. Check the local preset library.";
const WRITE: &str = "Could not update saved presets. Check the local preset library.";

fn path(id: NamespaceId) -> Result<PathBuf, String> {
    Ok(AppConfig::default_path()
        .map_err(|_| INVALID)?
        .with_file_name(format!("send-presets-{id}.json")))
}

fn read(path: &Path, id: NamespaceId) -> Result<Vec<Preset>, String> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Ok(meta) if meta.is_file() && meta.len() <= MAX_LIBRARY as u64 => {}
        _ => return Err(INVALID.into()),
    }
    let mut data = Vec::new();
    File::open(path)
        .map_err(|_| INVALID)?
        .take(MAX_LIBRARY as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|_| INVALID)?;
    if data.len() > MAX_LIBRARY {
        return Err(INVALID.into());
    }
    let saved: Vec<Preset> = serde_json::from_slice(&data).map_err(|_| INVALID)?;
    if saved.len() > 16 {
        return Err(INVALID.into());
    }
    let mut names = std::collections::HashSet::new();
    for preset in &saved {
        let bytes = serde_json::to_vec(preset).map_err(|_| INVALID)?;
        if preset.profile_id() != id
            || !names.insert(preset.alias().to_lowercase())
            || Preset::read(bytes.as_slice()).is_err()
        {
            return Err(INVALID.into());
        }
    }
    Ok(saved)
}

fn edit(path: &Path, preset: &Preset, remember: bool) -> Result<Vec<Preset>, String> {
    let dir = path.parent().ok_or(WRITE)?;
    fs::create_dir_all(dir).map_err(|_| WRITE)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("lock"))
        .map_err(|_| WRITE)?;
    lock.try_lock().map_err(|_| "Preset library is busy.")?;
    let mut saved = read(path, preset.profile_id())?;
    if remember {
        let name = preset.alias().to_lowercase();
        if saved
            .iter()
            .any(|entry| entry.alias().to_lowercase() == name)
        {
            return Err("Alias already saved. Forget it before replacing it.".into());
        }
        let bytes = serde_json::to_vec(preset).map_err(|_| WRITE)?;
        saved.push(Preset::read(bytes.as_slice())?);
    } else {
        let index = saved
            .iter()
            .position(|entry| entry == preset)
            .ok_or("Preset changed. Reopen saved presets.")?;
        saved.remove(index);
    }
    let bytes = serde_json::to_vec(&saved).map_err(|_| WRITE)?;
    if bytes.len() > MAX_LIBRARY || saved.len() > 16 {
        return Err("Saved presets are limited to 16 entries and 256 KiB per profile.".into());
    }
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|_| WRITE)?;
    tmp.write_all(&bytes).map_err(|_| WRITE)?;
    tmp.persist(path).map_err(|_| WRITE)?;
    Ok(saved)
}

impl SendDialog {
    pub(super) fn check_saved(&self, preset: &Preset) -> Result<(), String> {
        if self.preset.remembered && !read(&path(self.ns)?, self.ns)?.contains(preset) {
            return Err("Saved preset changed. Select it again before review.".into());
        }
        Ok(())
    }

    pub(super) fn library_controls(&mut self, ui: &mut egui::Ui) {
        if ui.button("Saved presets").clicked() {
            self.preset.saved = None;
            match path(self.ns).and_then(|file| read(&file, self.ns)) {
                Ok(saved) => self.preset.saved = Some(saved),
                Err(error) => self.error = Some(error),
            }
        }
        if let Some(preset) = self.preset.selected()
            && !self.preset.remembered
            && ui
                .button("Remember preset")
                .on_hover_text("Save a local copy including literal defaults, never the draft.")
                .clicked()
        {
            let result = self
                .resolve_route()
                .and_then(|_| edit(&path(self.ns)?, preset, true));
            match result {
                Ok(saved) => {
                    self.preset.saved = Some(saved);
                    self.preset.remembered = true;
                    self.error = None;
                }
                Err(error) => self.error = Some(error),
            }
        }
    }

    pub(super) fn show_saved(&mut self, ui: &mut egui::Ui) {
        enum Choice {
            Hide,
            Use(Preset),
            Forget(Preset),
        }
        let Some(saved) = &self.preset.saved else {
            return;
        };
        let mut choice = None;
        ui.horizontal(|ui| {
            let count = saved.len();
            ui.label(format!("Saved presets · {} · {count} entries", self.ns));
            if ui.small_button("Hide").clicked() {
                choice = Some(Choice::Hide);
            }
        });
        egui::ScrollArea::vertical()
            .id_salt("saved-presets")
            .max_height(128.0)
            .show(ui, |ui| {
                for entry in saved {
                    let target = EntityPath::from(entry.destination().scope());
                    ui.horizontal_wrapped(|ui| {
                        let label = format!("{} → {} {target}", entry.alias(), target.kind());
                        if ui.button(label).clicked() {
                            choice = Some(Choice::Use(entry.clone()));
                        }
                        if ui.small_button("Forget").clicked() {
                            choice = Some(Choice::Forget(entry.clone()));
                        }
                    });
                }
            });
        match choice {
            Some(Choice::Forget(entry)) => {
                match path(self.ns).and_then(|file| edit(&file, &entry, false)) {
                    Ok(entries) => {
                        if self.preset.selected() == Some(&entry) {
                            self.preset.selected = None;
                            self.preset.remembered = false;
                        }
                        self.preset.saved = Some(entries);
                        self.error = None;
                    }
                    Err(error) => self.error = Some(error),
                }
            }
            Some(Choice::Use(entry)) => {
                self.select_preset(Ok(entry));
                self.preset.remembered = true;
                self.preset.saved = None;
            }
            Some(Choice::Hide) => self.preset.saved = None,
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_snapshot_reopens_and_never_overwrites_a_changed_alias() {
        let dir = tempfile::tempdir().expect("directory");
        let file = dir.path().join("library.json");
        let dialog = super::super::tests::preset_dialog();
        let preset = dialog.preset.selected().expect("preset");
        edit(&file, preset, true).expect("remember");
        assert!(edit(&file, preset, true).is_err());
        let saved = read(&file, dialog.ns).expect("reopen");
        assert_eq!(saved.first(), Some(preset));
        assert!(read(&file, NamespaceId::from_u128(2)).is_err());
        let json = fs::read_to_string(&file).expect("snapshot");
        fs::write(&file, json.replace("second", "third")).expect("changed file");
        let changed = read(&file, dialog.ns).expect("changed");
        assert!(!changed.contains(preset));
        assert!(edit(&file, preset, false).is_err());
        assert_eq!(edit(&file, &changed[0], false).expect("forget"), []);
        assert_eq!(read(&file, dialog.ns).expect("reopen after forget"), []);
        fs::write(&file, "invalid").expect("malformed file");
        assert!(read(&file, dialog.ns).is_err());
    }
}
