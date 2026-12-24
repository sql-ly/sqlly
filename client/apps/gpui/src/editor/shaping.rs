use super::*;

/// Everything a cached shaped line depends on besides the line text itself.
/// A probe mismatch (font change, zoom, tab width, theme/family/mode switch —
/// captured by the full set of colors `syntax_runs` paints with) empties the
/// cache wholesale.
#[derive(PartialEq, Clone)]
pub(super) struct ShapeProbe {
    pub(super) font: Font,
    pub(super) font_size: Pixels,
    pub(super) tab_width: usize,
    /// The dialect the classifier runs under. Part of the probe because the
    /// same bytes highlight differently per engine (`#` opens a comment in
    /// MySQL and names a temp table in T-SQL), so a connection switch must
    /// drop every shaped line.
    pub(super) dialect: sqlly_lang::sqlmodel::Dialect,
    /// Concrete engine so engines sharing a parser family (ClickHouse vs MySQL)
    /// reshape lines when switching connections.
    pub(super) database_type: Option<sqlly_lang::sqlmodel::DatabaseType>,
    pub(super) colors: [Hsla; 11],
    /// Which word kinds draw bold.
    pub(super) bold: crate::preferences::SyntaxBoldPreferences,
    /// Address of the data-model name set bold resolves against, so a new
    /// catalog reshapes every line.
    pub(super) names: usize,
    /// Markdown colouring instead of SQL.
    pub(super) markdown: bool,
    /// KQL colouring instead of SQL (Kusto borrows the SQL Server dialect,
    /// so the dialect alone cannot tell the two apart).
    pub(super) kql: bool,
}

impl ShapeProbe {
    pub(super) fn current(
        font: &Font,
        font_size: Pixels,
        tab_width: usize,
        dialect: sqlly_lang::sqlmodel::Dialect,
    ) -> Self {
        Self {
            font: font.clone(),
            font_size,
            tab_width,
            dialect,
            database_type: None,
            colors: [
                Theme::text(),
                Theme::text_dim(),
                Theme::keyword(),
                Theme::string(),
                Theme::comment(),
                Theme::number(),
                Theme::kind_column(),
                Theme::function(),
                Theme::constant(),
                Theme::type_name(),
                Theme::variable(),
            ],
            bold: crate::preferences::SyntaxBoldPreferences::default(),
            names: 0,
            markdown: false,
            kql: false,
        }
    }

    pub(super) fn with_markdown(mut self, markdown: bool) -> Self {
        self.markdown = markdown;
        self
    }

    pub(super) fn with_kql(mut self, kql: bool) -> Self {
        self.kql = kql;
        self
    }

    pub(super) fn with_database_type(mut self, db: sqlly_lang::sqlmodel::DatabaseType) -> Self {
        self.database_type = Some(db);
        self
    }

    pub(super) fn with_bold(
        mut self,
        bold: crate::preferences::SyntaxBoldPreferences,
        names: &std::sync::Arc<crate::sql_syntax::SemanticNames>,
    ) -> Self {
        self.bold = bold;
        self.names = std::sync::Arc::as_ptr(names) as usize;
        self
    }
}

#[derive(Default)]
pub(super) struct ShapeCache {
    pub(super) probe: Option<ShapeProbe>,
    /// Per-line shaped text. Keys may carry a `\u{0}`-separated inlay signature after the line text.
    /// Wrapped in `Rc` so cache hits copy two pointers instead of cloning a ~3 KB `ShapedLine` + `TabMap`.
    pub(super) map: std::collections::HashMap<
        String,
        (std::rc::Rc<crate::tab_map::TabMap>, std::rc::Rc<ShapedLine>),
    >,
    /// Shaped gutter labels (`"1"`, `"2"`, …). Same probe as `map`, so a
    /// font/size/theme change drops both.
    pub(super) gutter: std::collections::HashMap<String, std::rc::Rc<ShapedLine>>,
    /// Per-editor-entity `(first_line, Rc::as_ptr(&shaped)...)` snapshot of what
    /// was last pushed into `SqlEditor::last_layout`, so steady-state repaints
    /// skip rebuilding `Vec<ShapedLine>` and `Vec<TabMap>`.
    pub(super) last_layout_sig: std::collections::HashMap<gpui::EntityId, (usize, Vec<usize>)>,
    /// Cached advance width of `"M"` keyed by `(font, font_size)` so
    /// `EditorElement::request_layout` does not re-shape `"M"` every frame.
    pub(super) em_width: Option<(Font, Pixels, Pixels)>,
}

impl ShapeCache {
    pub(super) fn get_em_width(&self, font: &Font, font_size: Pixels) -> Option<Pixels> {
        self.em_width
            .as_ref()
            .filter(|(f, s, _)| f == font && *s == font_size)
            .map(|(_, _, w)| *w)
    }

    pub(super) fn set_em_width(&mut self, font: Font, font_size: Pixels, width: Pixels) {
        self.em_width = Some((font, font_size, width));
    }

    /// Clear the cache when any shaping input other than line text changed.
    pub(super) fn sync_probe(&mut self, probe: &ShapeProbe) {
        if self.probe.as_ref() != Some(probe) {
            self.map.clear();
            self.gutter.clear();
            self.last_layout_sig.clear();
            self.probe = Some(probe.clone());
        }
    }

    pub(super) fn get(
        &self,
        line: &str,
    ) -> Option<(std::rc::Rc<crate::tab_map::TabMap>, std::rc::Rc<ShapedLine>)> {
        self.map
            .get(line)
            .map(|(m, s)| (std::rc::Rc::clone(m), std::rc::Rc::clone(s)))
    }

    pub(super) fn insert(
        &mut self,
        line: &str,
        value: (std::rc::Rc<crate::tab_map::TabMap>, std::rc::Rc<ShapedLine>),
    ) {
        // Backstop against unbounded growth on huge documents; a clear just
        // re-shapes the next frame's visible lines.
        if self.map.len() >= 4096 {
            self.map.clear();
            self.last_layout_sig.clear();
        }
        self.map.insert(line.to_string(), value);
    }

    pub(super) fn get_gutter(&self, label: &str) -> Option<std::rc::Rc<ShapedLine>> {
        self.gutter.get(label).map(std::rc::Rc::clone)
    }

    pub(super) fn insert_gutter(&mut self, label: &str, shaped: std::rc::Rc<ShapedLine>) {
        if self.gutter.len() >= 4096 {
            self.gutter.clear();
        }
        self.gutter.insert(label.to_string(), shaped);
    }
}
