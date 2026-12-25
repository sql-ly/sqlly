//! `sqlly-cli migrate-ads`: what the app's Move From Azure Data Studio would
//! bring over from a profile, and what it would leave. Reads only; nothing is
//! imported and no saved SQLLY data is opened.

use std::fmt::Write as _;
use std::path::PathBuf;

use clap::Args;
use serde_json::{Value, json};
use sqlly_core::tool_import::ads_profile::{
    AdsMigrationPlan, AdsProfile, AdsRoots, AdsSection, read_profile, section_counts,
};

use crate::agent::{CliError, ExitCode, emit};

#[derive(Debug, Clone, Args)]
pub struct MigrateAdsArgs {
    /// Azure Data Studio's `User` folder. Found automatically when left out.
    #[arg(long, value_name = "DIR")]
    pub profile_dir: Option<PathBuf>,
}

pub fn dispatch(args: &MigrateAdsArgs, json_envelope: bool) -> ExitCode {
    match load(args) {
        Ok(profile) => {
            let plan = profile.plan(cfg!(target_os = "macos"));
            emit(
                json_envelope,
                Some(report_text(&profile, &plan)),
                Ok(report_json(&profile, &plan)),
            )
        }
        Err(error) => emit(json_envelope, None, Err(error)),
    }
}

fn load(args: &MigrateAdsArgs) -> Result<AdsProfile, CliError> {
    let roots = AdsRoots::from_env();
    let dir = match &args.profile_dir {
        Some(dir) if !dir.is_dir() => {
            return Err(CliError::usage(format!(
                "{} is not a folder",
                dir.display()
            )));
        }
        Some(dir) => dir.clone(),
        None => roots.find_profiles().into_iter().next().ok_or_else(|| {
            CliError::usage(
                "no Azure Data Studio profile was found; pass its User folder with --profile-dir",
            )
        })?,
    };
    let profile = read_profile(&dir, &roots);
    if profile.is_empty() {
        return Err(CliError::usage(format!(
            "{} has no settings.json, keybindings.json or snippets/sql.json",
            dir.display()
        )));
    }
    Ok(profile)
}

fn sign_in(connection: &sqlly_core::ImportedConnection) -> &'static str {
    if connection.entra {
        "entra"
    } else if connection.parsed.integrated_security {
        "integrated"
    } else {
        "login"
    }
}

fn report_json(profile: &AdsProfile, plan: &AdsMigrationPlan) -> Value {
    json!({
        "profile_dir": profile.dir.display().to_string(),
        "counts": section_counts(plan),
        "connections": plan.connections.iter().map(|c| json!({
            "name": c.name,
            "engine": c.parsed.engine.display_name(),
            "server": c.parsed.server,
            "port": c.parsed.port,
            "database": c.parsed.database,
            "project": c.group,
            "color": c.group_color,
            "sign_in": sign_in(c),
            "username": c.parsed.username,
            "encrypted": c.encrypts(),
            "trust_server_certificate": c.parsed.trust_server_certificate.unwrap_or(false),
        })).collect::<Vec<_>>(),
        "snippets": plan.snippets.iter().map(|s| json!({
            "prefix": s.prefix,
            "description": s.description,
        })).collect::<Vec<_>>(),
        "quick_actions": plan.query_shortcuts.iter().map(|q| json!({
            "slot": q.slot,
            "text": q.text,
            "body": q.body,
        })).collect::<Vec<_>>(),
        "shortcuts": plan.shortcuts.iter().map(|s| json!({
            "keys": s.keys,
            "ads_command": s.command,
            "sqlly_command": s.target.id(),
        })).collect::<Vec<_>>(),
        "settings": plan.settings.iter().map(|s| json!({
            "key": s.key(),
            "value": s.value_text(),
        })).collect::<Vec<_>>(),
        "left_behind": plan.left_behind.iter().map(|l| json!({
            "section": l.section.id(),
            "name": l.name,
            "reason": l.reason.fallback(),
        })).collect::<Vec<_>>(),
        "changed_anything": false,
    })
}

fn report_text(profile: &AdsProfile, plan: &AdsMigrationPlan) -> String {
    let mut out = format!("Azure Data Studio profile: {}\n", profile.dir.display());
    for section in AdsSection::ALL {
        let lines = section_lines(plan, section);
        if lines.is_empty() {
            continue;
        }
        let _ = write!(
            out,
            "\nWould come over: {} ({})\n",
            section.id(),
            lines.len()
        );
        for line in lines {
            let _ = writeln!(out, "  {line}");
        }
    }
    if plan.item_count() == 0 {
        out.push_str("\nNothing in it can come over.\n");
    }
    if !plan.left_behind.is_empty() {
        let _ = write!(
            out,
            "\nWould stay behind, or not come over whole ({})\n",
            plan.left_behind.len()
        );
        for item in &plan.left_behind {
            let _ = writeln!(
                out,
                "  [{}] {}: {}",
                item.section.id(),
                item.name,
                item.reason.fallback()
            );
        }
    }
    out.push_str(
        "\nThis is a report; nothing was changed. The app also skips what you already have in \
         SQLLY.\nPasswords are not part of a profile: SQLLY asks for them on first connect.",
    );
    out
}

fn section_lines(plan: &AdsMigrationPlan, section: AdsSection) -> Vec<String> {
    match section {
        AdsSection::Connections => plan
            .connections
            .iter()
            .map(|c| {
                let mut line = format!("{}: {}", c.name, c.parsed.server);
                if let Some(port) = c.parsed.port {
                    let _ = write!(line, ":{port}");
                }
                if let Some(database) = &c.parsed.database {
                    let _ = write!(line, "/{database}");
                }
                if let Some(group) = &c.group {
                    let _ = write!(line, " in {group}");
                }
                let _ = write!(line, " [{}]", sign_in(c));
                if c.parsed.engine == sqlly_core::DatabaseType::SqlServer {
                    line.push_str(if c.encrypts() {
                        " encrypted"
                    } else {
                        " NOT encrypted"
                    });
                    if c.encrypts() && c.parsed.trust_server_certificate == Some(true) {
                        line.push_str(", certificate not checked");
                    }
                }
                line
            })
            .collect(),
        AdsSection::Snippets => plan
            .snippets
            .iter()
            .map(|s| format!("{}: {}", s.prefix, s.description))
            .collect(),
        AdsSection::Shortcuts => plan
            .query_shortcuts
            .iter()
            .map(|q| format!("quick action {}: {}", q.slot, q.text.replace('\n', " ")))
            .chain(
                plan.shortcuts
                    .iter()
                    .map(|s| format!("{}: {} -> {}", s.keys, s.command, s.target.id())),
            )
            .collect(),
        AdsSection::Settings => plan
            .settings
            .iter()
            .map(|s| format!("{} = {}", s.key(), s.value_text()))
            .collect(),
        AdsSection::Extensions => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_profile(dir: &std::path::Path) {
        std::fs::write(
            dir.join("settings.json"),
            r#"{"datasource.connections":[
                {"providerName":"MSSQL","options":{"connectionName":"Billing",
                 "server":"billing.example","password":"never-shown","authenticationType":"AzureMFA"}},
                {"providerName":"OTHER","options":{"connectionName":"Old","server":"x"}},
            ]}"#,
        )
        .unwrap();
    }

    #[test]
    fn reports_both_lists_without_a_secret() {
        let dir = tempfile::tempdir().unwrap();
        write_profile(dir.path());
        let profile = load(&MigrateAdsArgs {
            profile_dir: Some(dir.path().to_path_buf()),
        })
        .unwrap();
        let plan = profile.plan(false);
        let json = report_json(&profile, &plan);
        assert_eq!(json["connections"][0]["sign_in"], "entra");
        assert_eq!(json["connections"][0]["encrypted"], true);
        assert_eq!(json["connections"][0]["trust_server_certificate"], false);
        assert_eq!(json["counts"]["connections"], 1);
        assert_eq!(json["left_behind"][0]["name"], "Old");
        assert_eq!(json["changed_anything"], false);
        let text = report_text(&profile, &plan);
        assert!(
            text.contains("Billing: billing.example [entra] encrypted"),
            "{text}"
        );
        assert!(text.contains("[connections] Old:"), "{text}");
        assert!(!format!("{json}{text}").contains("never-shown"));
    }

    #[test]
    fn a_folder_without_a_profile_is_a_usage_error() {
        let dir = tempfile::tempdir().unwrap();
        let load = |profile_dir: PathBuf| {
            load(&MigrateAdsArgs {
                profile_dir: Some(profile_dir),
            })
        };
        assert!(load(dir.path().to_path_buf()).is_err());
        assert!(load(dir.path().join("missing")).is_err());
    }
}
