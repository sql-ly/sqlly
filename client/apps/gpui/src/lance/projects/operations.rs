//! Loading, binding, saving and exporting a project. Every file read, the
//! dataset probes and every write run off the UI thread.

use sqlly_retrieval::{
    PROJECT_MANIFEST_FILE, ProjectManifest, open_project, scan_project_artifacts,
};

use super::super::op_host;
use super::super::view_model::LanceErrorKind;
use super::model::{
    ProjectScanError, bound_targets, collect_project_files, create_empty_project, export_file_set,
    export_project_files, manifest_read_failure,
};
use super::resolver::probe_datasets;
use super::*;

fn failure(key: &'static str, detail: impl Into<String>) -> ProjectError {
    ProjectError {
        key,
        detail: detail.into(),
        problem: None,
        scan_limit: None,
    }
}

fn scan_failure(key: &'static str, error: ProjectScanError) -> ProjectError {
    match error {
        ProjectScanError::Limit(limit) => ProjectError {
            key,
            detail: String::new(),
            problem: None,
            scan_limit: Some(limit),
        },
        ProjectScanError::Detail(detail) => failure(key, detail),
    }
}

/// An invalid manifest, keeping the structured problem when the validator
/// gave one so the message can follow the app language.
fn invalid_manifest(error: sqlly_retrieval::RetrievalError) -> ProjectError {
    let problem = match &error {
        sqlly_retrieval::RetrievalError::InvalidProject(problem) => Some(problem.clone()),
        _ => None,
    };
    ProjectError {
        problem,
        ..failure("lance.projects.manifest_invalid", error.to_string())
    }
}

impl ProjectsView {
    pub(super) fn choose_project(&mut self, cx: &mut Context<Self>) {
        self.path_prompt = Some(op_host::pick_directory(
            cx,
            "lance.projects.open_prompt",
            |this, path, cx| {
                this.path_prompt = None;
                this.load_project(path, cx);
            },
        ));
    }

    /// New project: the user names a folder in a save dialog; an empty,
    /// valid manifest is written into it and the project opens. A folder
    /// that already holds a project is left alone (open it instead).
    pub(super) fn new_project(&mut self, cx: &mut Context<Self>) {
        let default_dir = op_host::default_export_directory();
        let prompt = cx.prompt_for_new_path(
            &default_dir,
            Some(&crate::localization::text(
                "lance.projects.new_suggested_name",
            )),
        );
        self.path_prompt = Some(cx.spawn(async move |this, cx| {
            let Some(dir) = prompt.await.ok().and_then(Result::ok).flatten() else {
                this.update(cx, |this, _| this.path_prompt = None).ok();
                return;
            };
            this.update(cx, |this, cx| {
                this.path_prompt = None;
                this.write_new_project(dir, cx);
            })
            .ok();
        }));
    }

    fn write_new_project(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        self.error = None;
        self.status = None;
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.save_operation,
            move |_cancellation| async move {
                create_empty_project(&dir)
                    .map(|_| dir)
                    .map_err(|(key, detail)| failure(key, detail))
            },
            |this, generation, result, cx| {
                match result {
                    Ok(dir) => {
                        if this.save_operation.succeed(generation) {
                            this.load_project(dir, cx);
                        }
                    }
                    Err(error) => {
                        op_host::record_failure(
                            &mut this.error,
                            &mut this.save_operation,
                            generation,
                            LanceErrorKind::Failed,
                            error,
                        );
                    }
                }
                cx.notify();
            },
        );
    }

    /// Reads and validates the manifest, then scans every file in the folder.
    pub(super) fn load_project(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        self.error = None;
        self.status = None;
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.load_operation,
            move |cancellation| async move {
                let path = dir.join(PROJECT_MANIFEST_FILE);
                let json = std::fs::read_to_string(&path).map_err(|error| {
                    let (key, detail) = manifest_read_failure(&path, &error);
                    failure(key, detail)
                })?;
                let manifest = ProjectManifest::from_json(&json).map_err(invalid_manifest)?;
                if cancellation.is_cancelled() {
                    return Ok(None);
                }
                let files = collect_project_files(&dir)
                    .map_err(|error| scan_failure("lance.projects.scan_failed", error))?;
                let scan = scan_project_artifacts(&files);
                Ok(Some(OpenedProject {
                    dir,
                    manifest,
                    scan,
                }))
            },
            |this, generation, result, cx| {
                match result {
                    Ok(None) => {
                        this.load_operation
                            .fail(generation, LanceErrorKind::Cancelled);
                    }
                    Ok(Some(project)) => {
                        if !this.load_operation.succeed(generation) {
                            return;
                        }
                        this.draft.retain_for(&project.manifest);
                        this.status =
                            Some(("lance.projects.loaded", project.manifest.name.clone()));
                        this.project = Some(project);
                        this.export_review = None;
                        this.invalidate_report();
                        this.controls_dirty = true;
                        this.rebuild_grids(cx);
                    }
                    Err(error) => {
                        op_host::record_failure(
                            &mut this.error,
                            &mut this.load_operation,
                            generation,
                            LanceErrorKind::Failed,
                            error,
                        );
                    }
                }
                cx.notify();
            },
        );
    }

    /// Binds the parameters and checks every pinned dataset read-only. A
    /// missing pin stays missing; the head is never substituted.
    pub(super) fn open_with_bindings(&mut self, cx: &mut Context<Self>) {
        let Some(project) = &self.project else {
            return;
        };
        let manifest = project.manifest.clone();
        let bindings = self.draft.bindings();
        let profiles = self.lance_profiles.clone();
        self.error = None;
        self.status = None;
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.open_operation,
            move |cancellation| async move {
                let targets = bound_targets(&manifest, &bindings);
                let lookup = |id: &str| {
                    profiles
                        .iter()
                        .find(|profile| profile.id.0.to_string() == id)
                        .cloned()
                };
                let resolver =
                    match probe_datasets(&manifest, &targets, lookup, &cancellation).await {
                        Ok(resolver) => resolver,
                        Err(sqlly_lance::LanceError::Cancelled) => return Ok(None),
                        Err(error) => {
                            return Err(failure("lance.projects.open_failed", error.to_string()));
                        }
                    };
                open_project(&manifest, &bindings, &resolver)
                    .map(Some)
                    .map_err(|error| failure("lance.projects.open_failed", error.to_string()))
            },
            |this, generation, result, cx| {
                match result {
                    Ok(None) => {
                        this.open_operation
                            .fail(generation, LanceErrorKind::Cancelled);
                    }
                    Ok(Some(report)) => {
                        if !this.open_operation.succeed(generation) {
                            return;
                        }
                        this.report = Some(report);
                        this.rebuild_grids(cx);
                    }
                    Err(error) => {
                        op_host::record_failure(
                            &mut this.error,
                            &mut this.open_operation,
                            generation,
                            LanceErrorKind::Failed,
                            error,
                        );
                    }
                }
                cx.notify();
            },
        );
    }

    /// Rewrites the project file in canonical form (sorted keys, LF, final
    /// newline) so it diffs cleanly in Git.
    pub(super) fn save_canonical(&mut self, cx: &mut Context<Self>) {
        let Some(project) = &self.project else {
            return;
        };
        let manifest = project.manifest.clone();
        let path = project.dir.join(PROJECT_MANIFEST_FILE);
        self.error = None;
        self.status = None;
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.save_operation,
            move |_cancellation| async move {
                let json = manifest
                    .to_canonical_json()
                    .map_err(|error| failure("lance.projects.save_failed", error.to_string()))?;
                std::fs::write(&path, json).map_err(|error| {
                    failure(
                        "lance.projects.save_failed",
                        format!("{}: {error}", path.display()),
                    )
                })?;
                Ok(path)
            },
            |this, generation, result, cx| {
                match result {
                    Ok(path) => {
                        if this.save_operation.succeed(generation) {
                            this.status =
                                Some(("lance.projects.saved", path.display().to_string()));
                            cx.emit(ProjectsEvent::Saved(path));
                        }
                    }
                    Err(error) => {
                        op_host::record_failure(
                            &mut this.error,
                            &mut this.save_operation,
                            generation,
                            LanceErrorKind::Failed,
                            error,
                        );
                    }
                }
                cx.notify();
            },
        );
    }

    /// Scans exactly what an export would write before anything is written.
    pub(super) fn review_export(&mut self, cx: &mut Context<Self>) {
        let Some(project) = &self.project else {
            return;
        };
        let manifest = project.manifest.clone();
        let dir = project.dir.clone();
        self.error = None;
        self.status = None;
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.save_operation,
            move |_cancellation| async move {
                let files = export_file_set(&manifest, &dir)
                    .map_err(|error| scan_failure("lance.projects.export_failed", error))?;
                Ok(scan_project_artifacts(&files))
            },
            |this, generation, result, cx| {
                match result {
                    Ok(report) => {
                        if this.save_operation.succeed(generation) {
                            this.export_review = Some(ExportReview {
                                report,
                                acknowledged: false,
                            });
                            this.rebuild_grids(cx);
                        }
                    }
                    Err(error) => {
                        op_host::record_failure(
                            &mut this.error,
                            &mut this.save_operation,
                            generation,
                            LanceErrorKind::Failed,
                            error,
                        );
                    }
                }
                cx.notify();
            },
        );
    }

    pub(super) fn choose_export_folder(&mut self, cx: &mut Context<Self>) {
        let ready = self
            .export_review
            .as_ref()
            .is_some_and(|review| review.report.passed() || review.acknowledged);
        if !ready {
            return;
        }
        self.path_prompt = Some(op_host::pick_directory(
            cx,
            "lance.projects.export_prompt",
            |this, path, cx| {
                this.path_prompt = None;
                this.export_to(path, cx);
            },
        ));
    }

    /// Writes the reviewed file set into `target`. Refuses a folder that
    /// already holds a project file so nothing is overwritten silently.
    fn export_to(&mut self, target: PathBuf, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        let Some(project) = &self.project else {
            return;
        };
        let manifest = project.manifest.clone();
        let source = project.dir.clone();
        self.error = None;
        self.status = None;
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.save_operation,
            move |cancellation| async move {
                if target.join(PROJECT_MANIFEST_FILE).exists() {
                    return Err(failure(
                        "lance.projects.export_exists",
                        target.display().to_string(),
                    ));
                }
                let exported = export_project_files(&manifest, &source, &target, &cancellation)
                    .map_err(|error| scan_failure("lance.projects.export_failed", error))?;
                Ok(exported.then_some(target))
            },
            |this, generation, result, cx| {
                match result {
                    Ok(None) => {
                        this.save_operation
                            .fail(generation, LanceErrorKind::Cancelled);
                    }
                    Ok(Some(path)) => {
                        if this.save_operation.succeed(generation) {
                            this.status =
                                Some(("lance.projects.exported", path.display().to_string()));
                            cx.emit(ProjectsEvent::Saved(path));
                        }
                    }
                    Err(error) => {
                        op_host::record_failure(
                            &mut this.error,
                            &mut this.save_operation,
                            generation,
                            LanceErrorKind::Failed,
                            error,
                        );
                    }
                }
                cx.notify();
            },
        );
    }

    pub(super) fn set_export_acknowledged(&mut self, acknowledged: bool, cx: &mut Context<Self>) {
        if let Some(review) = self.export_review.as_mut() {
            review.acknowledged = acknowledged;
        }
        cx.notify();
    }
}
