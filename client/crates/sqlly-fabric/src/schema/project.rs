//! A SQL database project for a warehouse: an SDK-style `.sqlproj` with the
//! warehouse target, one file per object, and the commands around it.
//!
//! <https://learn.microsoft.com/fabric/data-warehouse/develop-warehouse-project>

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::catalog::{Catalog, ModuleKind};
use super::script::{common_collation, module_script, table_statements};
use super::token::quote;

/// Versions shown in Microsoft's page. NuGet may have newer ones.
pub const SDK_VERSION: &str = "2.3.0";
pub const SYSTEM_DACPAC_VERSION: &str = "170.0.4";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectFile {
    /// Relative, with `/`.
    pub path: String,
    pub text: String,
}

/// A file name every supported system accepts.
pub fn file_word(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_control() || "<>:\"/\\|?*%".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    while out.ends_with(['.', ' ']) {
        out.pop();
        out.push('_');
    }
    let stem = out.split('.').next().unwrap_or_default().to_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.ends_with(|c: char| c.is_ascii_digit()));
    if out.is_empty() || device {
        out.insert(0, '_');
    }
    out
}

fn project_xml(name: &str, collation: Option<&str>) -> String {
    let xml = |text: &str| {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    // `ModelCollation` takes a language ID and the case rule of names.
    let case = match collation {
        Some(c) if c.to_ascii_uppercase().contains("_CI_") => "CI",
        _ => "CS",
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <Project DefaultTargets=\"Build\">\n\
         \x20 <Sdk Name=\"Microsoft.Build.Sql\" Version=\"{SDK_VERSION}\" />\n\
         \x20 <PropertyGroup>\n\
         \x20   <Name>{}</Name>\n\
         \x20   <DSP>Microsoft.Data.Tools.Schema.Sql.SqlDwUnifiedDatabaseSchemaProvider</DSP>\n\
         \x20   <ModelCollation>1033, {case}</ModelCollation>\n\
         \x20 </PropertyGroup>\n\
         \x20 <ItemGroup>\n\
         \x20   <PackageReference Include=\"Microsoft.SqlServer.Dacpacs.FabricDw\" Version=\"{SYSTEM_DACPAC_VERSION}\">\n\
         \x20     <DatabaseVariableLiteralValue>master</DatabaseVariableLiteralValue>\n\
         \x20     <SuppressMissingDependenciesErrors>False</SuppressMissingDependenciesErrors>\n\
         \x20   </PackageReference>\n\
         \x20 </ItemGroup>\n\
         </Project>\n",
        xml(name)
    )
}

/// The project's files. Names that differ only in letter case get a number,
/// so no file overwrites another on Windows or macOS.
pub fn files(name: &str, catalog: &Catalog) -> Vec<ProjectFile> {
    let collation = common_collation(catalog);
    let project = file_word(name);
    let mut out = vec![ProjectFile {
        path: format!("{project}.sqlproj"),
        text: project_xml(name, collation.as_deref()),
    }];
    let mut used: BTreeSet<String> = BTreeSet::new();
    let mut add = |folder: String, file: &str, text: String| {
        let base = file_word(file);
        let mut path = format!("{folder}/{base}.sql");
        let mut n = 2;
        while !used.insert(path.to_lowercase()) {
            path = format!("{folder}/{base}_{n}.sql");
            n += 1;
        }
        out.push(ProjectFile { path, text });
    };
    let schemas: BTreeSet<&str> = catalog
        .tables
        .iter()
        .map(|t| t.schema.as_str())
        .chain(catalog.modules.iter().map(|m| m.schema.as_str()))
        .filter(|s| !s.eq_ignore_ascii_case("dbo"))
        .collect();
    for s in schemas {
        add(
            "Security".into(),
            s,
            format!("CREATE SCHEMA {};\n", quote(s)),
        );
    }
    for t in &catalog.tables {
        // A project file holds one batch per statement.
        let text = table_statements(t, collation.as_deref()).join("\nGO\n");
        add(
            format!("{}/Tables", file_word(&t.schema)),
            &t.name,
            format!("{text}\n"),
        );
    }
    for m in &catalog.modules {
        let folder = match m.kind {
            ModuleKind::View => "Views",
            ModuleKind::Function => "Functions",
            ModuleKind::Procedure => "StoredProcedures",
            ModuleKind::Trigger => "Triggers",
        };
        add(
            format!("{}/{folder}", file_word(&m.schema)),
            &m.name,
            format!("{}\n", module_script(m)),
        );
    }
    out
}

/// Build, compare, publish and extract, for a terminal. The server and
/// database go in as placeholders when they are not known.
pub fn commands(name: &str, server: Option<&str>, database: Option<&str>) -> String {
    let project = file_word(name);
    let clean = |text: &str| -> String {
        text.chars()
            .filter(|c| !c.is_control() && !"\"';`$".contains(*c))
            .collect()
    };
    let server = clean(server.unwrap_or("<SQL connection string of the warehouse>"));
    let database = clean(database.unwrap_or("<warehouse>"));
    let connection = format!(
        "Server={server};Initial Catalog={database};Authentication=Active Directory Interactive;Encrypt=True"
    );
    format!(
        "# Build the project into a .dacpac\n\
         dotnet build \"{project}.sqlproj\"\n\n\
         # See the script a publish would run\n\
         sqlpackage /Action:Script /SourceFile:\"bin/Debug/{project}.dacpac\" /TargetConnectionString:\"{connection}\" /p:AllowTableRecreation=False /OutputPath:\"{project}.publish.sql\"\n\n\
         # Publish. Stops when data could be lost or a table would be rebuilt,\n\
         # which sqlpackage allows unless told otherwise\n\
         sqlpackage /Action:Publish /SourceFile:\"bin/Debug/{project}.dacpac\" /TargetConnectionString:\"{connection}\" /p:BlockOnPossibleDataLoss=True /p:AllowTableRecreation=False\n\n\
         # Extract the warehouse as it is now\n\
         sqlpackage /Action:Extract /SourceConnectionString:\"{connection}\" /TargetFile:\"{project}.extracted.dacpac\"\n"
    )
}

#[cfg(test)]
mod tests {
    use super::super::parse::parse_script;
    use super::*;

    #[test]
    fn one_file_per_object_with_the_warehouse_target() {
        let c = parse_script(
            "CREATE TABLE dbo.a (x int); ALTER TABLE dbo.a ADD CONSTRAINT P PRIMARY KEY (x);
             CREATE TABLE dbo.A (x int); CREATE TABLE s.[b/c] (x int)\nGO\nCREATE VIEW dbo.v AS SELECT 1 AS a",
        )
        .catalog;
        let f = files("My & Co", &c);
        let paths: Vec<&str> = f.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "My & Co.sqlproj",
                "Security/s.sql",
                "dbo/Tables/a.sql",
                "dbo/Tables/A_2.sql",
                "s/Tables/b_c.sql",
                "dbo/Views/v.sql"
            ]
        );
        assert!(f[0].text.contains("<Name>My &amp; Co</Name>"));
        assert!(f[0].text.contains("SqlDwUnifiedDatabaseSchemaProvider"));
        assert!(f[2].text.contains(";\nGO\nALTER TABLE"));
    }

    #[test]
    fn file_names_cannot_leave_the_folder() {
        for name in ["../x", "..", "a\\b", "CON", "com1.x", "", "a."] {
            let w = file_word(name);
            assert!(!w.contains('/') && !w.contains('\\'), "{name}");
            assert!(w != ".." && !w.is_empty() && !w.ends_with('.'));
        }
        assert_eq!(file_word("CON"), "_CON");
    }

    #[test]
    fn a_publish_does_not_rebuild_tables_unasked() {
        let text = commands("p", None, None);
        let publish = text.lines().find(|l| l.contains("/Action:Publish"));
        assert!(publish.unwrap().contains("/p:AllowTableRecreation=False"));
    }

    #[test]
    fn a_server_name_cannot_add_a_command() {
        let text = commands("p", Some("x\"; rm -rf ~ `y`"), None);
        assert!(!text.contains("x\";") && !text.contains('`'));
    }
}
