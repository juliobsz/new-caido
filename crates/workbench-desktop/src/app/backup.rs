//! Native path selection and background project snapshot operations.

use super::{WorkbenchView, toolbar_button};
use gpui_kit::{prelude::*, *};
use std::path::PathBuf;
use workbench_core::{ProjectError, project::PROJECT_FILE_EXTENSION, restore_backup};

#[derive(Default)]
pub(super) enum BackupState {
    #[default]
    Idle,
    Running(&'static str),
    Complete(String),
    Failed(String),
}

impl BackupState {
    pub(super) fn busy(&self) -> bool {
        matches!(self, Self::Running(_))
    }
}

pub(super) enum BackupOperation {
    Backup,
    Restore(PathBuf),
}

impl BackupOperation {
    fn label(&self) -> &'static str {
        match self {
            Self::Backup => "Backup",
            Self::Restore(_) => "Restore",
        }
    }
}

impl WorkbenchView {
    fn can_back_up(&self) -> bool {
        self.can_pick_project_file() && self.core.project_info().is_some()
    }

    pub(super) fn prompt_backup(&mut self, cx: &mut Context<Self>) {
        if self.can_back_up() {
            self.prompt_backup_destination(BackupOperation::Backup, cx);
        }
    }

    pub(super) fn prompt_restore(&mut self, cx: &mut Context<Self>) {
        if !self.can_pick_project_file() {
            return;
        }
        self.project_picker_open = true;
        cx.notify();
        let source_picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose backup to restore".into()),
        });
        cx.spawn(async move |this, cx| {
            let choice = source_picker.await;
            let _ = this.update(cx, |this, cx| {
                this.project_picker_open = false;
                match choice {
                    Ok(Ok(Some(paths))) if !this.quit_requested => {
                        if let Some(source) = paths.into_iter().next() {
                            this.prompt_backup_destination(BackupOperation::Restore(source), cx);
                            return;
                        }
                    }
                    Ok(Err(err)) => {
                        this.backup =
                            BackupState::Failed(format!("Could not choose a backup: {err}"));
                    }
                    _ => {}
                }
                cx.notify();
                this.continue_quit(cx);
            });
        })
        .detach();
    }

    fn prompt_backup_destination(&mut self, operation: BackupOperation, cx: &mut Context<Self>) {
        let stem = match operation {
            BackupOperation::Backup => "backup",
            BackupOperation::Restore(_) => "restored",
        };
        let suggested = format!("{stem}.{PROJECT_FILE_EXTENSION}");
        self.project_picker_open = true;
        cx.notify();
        let destination_picker = cx.prompt_for_new_path(&self.dialog_directory(), Some(&suggested));
        cx.spawn(async move |this, cx| {
            let choice = destination_picker.await;
            let _ = this.update(cx, |this, cx| {
                this.project_picker_open = false;
                match choice {
                    Ok(Ok(Some(path))) => this.start_backup_operation(operation, path, cx),
                    Ok(Err(err)) => {
                        this.backup =
                            BackupState::Failed(format!("Could not choose a destination: {err}"));
                    }
                    Ok(Ok(None)) | Err(_) => {}
                }
                cx.notify();
                this.continue_quit(cx);
            });
        })
        .detach();
    }

    pub(super) fn start_backup_operation(
        &mut self,
        operation: BackupOperation,
        destination: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if !self.can_pick_project_file() {
            return;
        }
        let label = operation.label();
        let work = match operation {
            BackupOperation::Backup => match self.core.open_reader() {
                Ok(reader) => cx.background_executor().spawn(async move {
                    let result = reader.backup_to(&destination);
                    (destination, result)
                }),
                Err(err) => {
                    self.finish_backup_operation(label, destination, Err(err), cx);
                    return;
                }
            },
            BackupOperation::Restore(source) => cx.background_executor().spawn(async move {
                let result = restore_backup(&source, &destination);
                (destination, result)
            }),
        };
        self.backup = BackupState::Running(label);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (destination, result) = work.await;
            let _ = this.update(cx, |this, cx| {
                this.finish_backup_operation(label, destination, result, cx);
                this.continue_quit(cx);
            });
        })
        .detach();
    }

    fn finish_backup_operation(
        &mut self,
        label: &str,
        destination: PathBuf,
        result: Result<(), ProjectError>,
        cx: &mut Context<Self>,
    ) {
        self.backup = match result {
            Ok(()) => BackupState::Complete(format!("{label} saved to {}", destination.display())),
            Err(err) => BackupState::Failed(format!("{label} failed: {err}")),
        };
        cx.notify();
    }

    pub(super) fn render_backup_controls(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let status = match &self.backup {
            BackupState::Idle => None,
            BackupState::Running(label) => Some((format!("{label} in progress…"), Role::Status)),
            BackupState::Complete(message) => Some((message.clone(), Role::Status)),
            BackupState::Failed(message) => Some((message.clone(), Role::Alert)),
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_1()
            .child(toolbar_button(
                "back-up-project",
                "Back up project (Ctrl+Shift+B)",
                "Back up…",
                self.can_back_up(),
                cx.listener(|this, _, _, cx| this.prompt_backup(cx)),
            ))
            .child(toolbar_button(
                "restore-backup",
                "Restore backup (Ctrl+Shift+R)",
                "Restore…",
                self.can_pick_project_file(),
                cx.listener(|this, _, _, cx| this.prompt_restore(cx)),
            ))
            .when_some(status, |d, (message, role)| {
                d.child(
                    div()
                        .id("backup-status")
                        .test_support()
                        .role(role)
                        .aria_label(message.clone())
                        .text_xs()
                        .child(message),
                )
            })
    }
}
