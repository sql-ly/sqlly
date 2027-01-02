//! Gives each open SQL file the style file its folder calls for.

use super::*;

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;
    use crate::editor::StyleContext;
    use sqlly_intel::style_rules::discover;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// How often the disk is asked again while the same files are open.
    const RECHECK: Duration = Duration::from_secs(2);

    /// When the disk was last asked, and about which files.
    #[derive(Default)]
    struct StyleSync {
        files: Vec<String>,
        checked: Option<Instant>,
        running: bool,
    }

    impl gpui::Global for StyleSync {}

    /// The style context for `file`: `current` when nothing changed on disk.
    fn find(file: &Path, current: Option<Arc<StyleContext>>) -> Option<Arc<StyleContext>> {
        let style_path = discover::find(file)?;
        let relative = discover::relative(&style_path, file);
        let stamp = std::fs::metadata(&style_path)
            .ok()
            .and_then(|m| Some((m.modified().ok()?, m.len())));
        if let Some(current) = current
            && current.style_path == style_path
            // Saved to another folder, other overrides may apply.
            && current.relative == relative
            && stamp.is_some()
            && current.stamp == stamp
        {
            return Some(current);
        }
        let style = discover::load(&style_path);
        Some(Arc::new(StyleContext::new(
            style_path, stamp, style, &relative,
        )))
    }

    impl AppView {
        /// Looks for style files off the UI thread and hands each editor its
        /// own. Runs when a tab becomes file-backed and on every file-watch
        /// tick, so an edited style file takes effect by itself.
        pub(in crate::app) fn sync_style_rules(&mut self, cx: &mut Context<Self>) {
            use sqlly_core::release::{Feature, is_released};
            if !is_released(Feature::StyleRules) {
                return;
            }
            let mut wanted = Vec::new();
            for tab in &self.tabs {
                let current = tab.editor.read(cx).style_context().cloned();
                match &tab.file_path {
                    Some(file) if !tab.is_notebook() => wanted.push((file.clone(), current)),
                    _ if current.is_some() => {
                        tab.editor
                            .clone()
                            .update(cx, |editor, cx| editor.set_style_context(None, cx));
                    }
                    _ => {}
                }
            }
            let files: Vec<String> = wanted.iter().map(|(file, _)| file.clone()).collect();
            let state = cx.default_global::<StyleSync>();
            let recent = state.checked.is_some_and(|at| at.elapsed() < RECHECK);
            if files.is_empty() || state.running || (recent && state.files == files) {
                return;
            }
            state.files = files;
            state.checked = Some(Instant::now());
            state.running = true;
            let task = cx.background_spawn(async move {
                wanted
                    .into_iter()
                    .map(|(file, current)| {
                        let found = find(Path::new(&file), current);
                        (file, found)
                    })
                    .collect::<Vec<_>>()
            });
            cx.spawn(async move |this, cx| {
                let found = task.await;
                // Also when this window was closed meanwhile, or the other
                // windows would never look again.
                cx.update(|cx| cx.default_global::<StyleSync>().running = false);
                this.update(cx, |this, cx| this.attach_styles(&found, cx))
                    .ok();
            })
            .detach();
        }

        fn attach_styles(
            &mut self,
            found: &[(String, Option<Arc<StyleContext>>)],
            cx: &mut Context<Self>,
        ) {
            for tab in &self.tabs {
                let Some(file) = &tab.file_path else {
                    continue;
                };
                let Some((_, context)) = found.iter().find(|(name, _)| name == file) else {
                    continue;
                };
                let same = match (tab.editor.read(cx).style_context(), context) {
                    (None, None) => true,
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    _ => false,
                };
                if !same {
                    let context = context.clone();
                    tab.editor
                        .clone()
                        .update(cx, |editor, cx| editor.set_style_context(context, cx));
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_file_that_moved_gets_the_style_of_its_new_folder() {
            let dir = tempfile::tempdir().unwrap();
            let style = "rules:\n  select-star: error\nexclude: [vendor/]\n";
            std::fs::write(dir.path().join(".sqlly-style.yml"), style).unwrap();
            for folder in ["models", "vendor"] {
                std::fs::create_dir(dir.path().join(folder)).unwrap();
            }
            let models = dir.path().join("models/a.sql");
            let first = find(&models, None).unwrap();
            let again = find(&models, Some(first.clone())).unwrap();
            assert!(Arc::ptr_eq(&first, &again));
            let moved = find(&dir.path().join("vendor/a.sql"), Some(first)).unwrap();
            assert_eq!(moved.relative, "vendor/a.sql");
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl AppView {
    /// The browser has no folders to look for a style file in.
    pub(super) fn sync_style_rules(&mut self, _: &mut Context<Self>) {}
}
