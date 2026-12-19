//! The wordlist file manager (`workbench_core::tools::files`): built-in and
//! imported files under the app data directory, shared by every project.
//! Listing, import and preview run on the background executor.

use std::path::{Path, PathBuf};

use gpui_kit::*;
use workbench_core::tools::files::{Builtin, FileId, FileInfo, FileManager};

use super::{AppState, ToastLevel};

/// Bytes shown in the preview.
pub(crate) const PREVIEW_BYTES: u64 = 64 * 1024;

/// Display name of a file.
pub(crate) fn file_name(id: &FileId) -> String {
    match id {
        FileId::Builtin(Builtin::NumericBoundaries) => "Numeric boundaries".into(),
        FileId::Builtin(Builtin::TextBoundaries) => "Text boundaries".into(),
        FileId::Builtin(Builtin::CalendarDates) => "Calendar dates".into(),
        FileId::Imported(name) => name.clone(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Preview {
    pub id: FileId,
    pub text: String,
    /// Whether the file is longer than the preview.
    pub truncated: bool,
}

#[derive(Default)]
pub(crate) struct FilesState {
    /// Override of the wordlist root's parent (tests).
    pub(crate) root: Option<PathBuf>,
    pub(crate) files: Vec<FileInfo>,
    pub(crate) loaded: bool,
    pub(crate) loading: bool,
    pub(crate) error: Option<String>,
    pub(crate) selected: Option<FileId>,
    pub(crate) preview: Option<Preview>,
    pub(crate) picking: bool,
}

impl AppState {
    fn file_manager(&self) -> std::io::Result<FileManager> {
        let dir = self
            .files
            .root
            .clone()
            .unwrap_or_else(|| self.settings.data_dir());
        FileManager::new(dir)
    }

    /// Lists the files once (the page calls this when first shown).
    pub(crate) fn ensure_files_loaded(&mut self, cx: &mut Context<Self>) {
        if !self.files.loaded && !self.files.loading {
            self.load_files(cx);
        }
    }

    pub fn load_files(&mut self, cx: &mut Context<Self>) {
        let manager = self.file_manager();
        self.files.loading = true;
        cx.notify();
        let work = cx
            .background_executor()
            .spawn(async move { manager.and_then(|m| m.list()) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| {
                this.files.loading = false;
                this.files.loaded = true;
                match result {
                    Ok(files) => {
                        this.files.files = files;
                        this.files.error = None;
                        let keep = this
                            .files
                            .selected
                            .clone()
                            .filter(|id| this.files.files.iter().any(|f| &f.id == id));
                        let selected =
                            keep.or_else(|| this.files.files.first().map(|f| f.id.clone()));
                        this.files.selected = None;
                        if let Some(id) = selected {
                            this.select_file(id, cx);
                        }
                    }
                    Err(err) => this.files.error = Some(format!("Could not list files: {err}")),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn select_file(&mut self, id: FileId, cx: &mut Context<Self>) {
        if self.files.selected.as_ref() == Some(&id) {
            return;
        }
        self.files.selected = Some(id.clone());
        self.files.preview = None;
        cx.notify();
        let manager = self.file_manager();
        let size = self
            .files
            .files
            .iter()
            .find(|f| f.id == id)
            .map_or(0, |f| f.size);
        let work = cx.background_executor().spawn({
            let id = id.clone();
            async move { manager.and_then(|m| m.preview(&id, PREVIEW_BYTES)) }
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| {
                if this.files.selected.as_ref() != Some(&id) {
                    return;
                }
                match result {
                    Ok(bytes) => {
                        this.files.preview = Some(Preview {
                            id,
                            text: String::from_utf8_lossy(&bytes).into_owned(),
                            truncated: size > bytes.len() as u64,
                        })
                    }
                    Err(err) => this.files.error = Some(format!("Could not read the file: {err}")),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn prompt_import_file(&mut self, cx: &mut Context<Self>) {
        if self.files.picking {
            return;
        }
        self.files.picking = true;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Import wordlists".into()),
        });
        cx.spawn(async move |this, cx| {
            let choice = rx.await;
            this.update(cx, |this, cx| {
                this.files.picking = false;
                if let Ok(Ok(Some(paths))) = choice {
                    for path in paths {
                        this.import_file(&path, None, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Imports `path` as `name` (default: its file name).
    pub fn import_file(&mut self, path: &Path, name: Option<String>, cx: &mut Context<Self>) {
        let name = name.unwrap_or_else(|| {
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
        let manager = self.file_manager();
        let path = path.to_path_buf();
        let work = cx.background_executor().spawn({
            let name = name.clone();
            async move { manager.and_then(|m| m.import(&path, &name)) }
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| match result {
                Ok(info) => {
                    this.toast(
                        ToastLevel::Success,
                        format!("Imported {name} ({} lines).", info.lines),
                        cx,
                    );
                    this.files.selected = Some(info.id);
                    this.load_files(cx);
                }
                Err(err) => this.toast(
                    ToastLevel::Error,
                    format!("Could not import {name}: {err}"),
                    cx,
                ),
            })
            .ok();
        })
        .detach();
    }

    pub fn rename_file(&mut self, id: &FileId, name: &str, cx: &mut Context<Self>) {
        let result = self.file_manager().and_then(|m| m.rename(id, name.trim()));
        match result {
            Ok(new_id) => {
                self.files.selected = Some(new_id);
                self.toast(
                    ToastLevel::Success,
                    format!("Renamed to {}.", name.trim()),
                    cx,
                );
                self.load_files(cx);
            }
            Err(err) => self.toast(ToastLevel::Error, format!("Could not rename: {err}"), cx),
        }
    }

    pub fn delete_file(&mut self, id: &FileId, cx: &mut Context<Self>) {
        match self.file_manager().and_then(|m| m.delete(id)) {
            Ok(()) => {
                self.files.selected = None;
                self.files.preview = None;
                self.toast(ToastLevel::Info, format!("Deleted {}.", file_name(id)), cx);
                self.load_files(cx);
            }
            Err(err) => self.toast(ToastLevel::Error, format!("Could not delete: {err}"), cx),
        }
    }
}
