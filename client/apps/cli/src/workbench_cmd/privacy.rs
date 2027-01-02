//! `sqlly-cli privacy`: what may leave this computer, and the offline switch.
//! The app, the CLI and `sqlly-cli mcp` read the same setting.

use serde_json::json;
use sqlly_ai::outbound::{self, AiPreview, OFFLINE_ENV, Policy, Status};
use sqlly_services::ai_privacy::{
    describe, offered_features, offline_limits, offline_text, preview_limits, preview_text,
};

use crate::agent::ExitCode;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Turn offline mode on or off for the app and the command line.
    #[arg(long, value_name = "ON|OFF", value_parser = ["on", "off"])]
    offline: Option<String>,
    /// When the app shows an AI request before sending it.
    #[arg(long, value_name = "WHEN", value_parser = ["first_time", "elsewhere", "all", "never"])]
    ai_preview: Option<String>,
    /// Save the change. Without it, the change is only printed.
    #[arg(long)]
    yes: bool,
}

impl Args {
    pub fn saves(&self) -> bool {
        self.yes
    }
}

pub async fn run(args: Args, json: bool) -> ExitCode {
    let status = outbound::status();
    if args.offline.is_none() && args.ai_preview.is_none() {
        print_status(&status, json);
        return ExitCode::Ok;
    }
    if !args.yes {
        let mut wanted = status.saved;
        apply(&args, &mut wanted);
        if json {
            println!("{}", json!({ "saved": false, "change": wanted }));
        } else {
            println!("Would save: {}", policy_text(wanted));
            println!("Nothing was changed. Add --yes to save it.");
        }
        return ExitCode::Ok;
    }
    match outbound::change_policy(|policy| apply(&args, policy)) {
        Ok(status) => {
            let wanted = status.saved;
            if json {
                println!("{}", json!({ "saved": true, "change": wanted }));
            } else {
                println!("Saved: {}", policy_text(wanted));
            }
            if status.forced_by_environment && !wanted.offline {
                eprintln!("{OFFLINE_ENV} is set, so offline mode stays on here.");
            }
            ExitCode::Ok
        }
        Err(error) => {
            eprintln!("Could not save the privacy settings: {error}");
            ExitCode::Error
        }
    }
}

/// Change only the settings that were named.
fn apply(args: &Args, policy: &mut Policy) {
    if let Some(offline) = args.offline.as_deref() {
        policy.offline = offline == "on";
    }
    if let Some(mode) = args.ai_preview.as_deref().and_then(AiPreview::from_id) {
        policy.ai_preview = mode;
    }
}

fn policy_text(policy: Policy) -> String {
    format!(
        "offline mode {}; show AI requests first: {}",
        if policy.offline { "on" } else { "off" },
        preview_text(policy.ai_preview).fallback()
    )
}

fn print_status(status: &Status, json: bool) {
    if json {
        let features: Vec<_> = offered_features()
            .map(|feature| {
                let info = describe(feature);
                json!({
                    "id": feature.id(),
                    "name": info.name.fallback(),
                    "hosts": info.hosts,
                    "sends": info.sends.fallback(),
                    "offline": offline_text(feature).fallback(),
                })
            })
            .collect();
        println!(
            "{}",
            json!({
                "offline": status.policy.offline,
                "offline_forced_by_environment": status.forced_by_environment,
                "ai_preview": status.policy.ai_preview,
                "problem": status.problem,
                "offline_limits": offline_limits().fallback(),
                "preview_limits": preview_limits().fallback(),
                "features": features,
            })
        );
        return;
    }
    println!("Now: {}", policy_text(status.policy));
    if status.forced_by_environment {
        println!("Offline mode is set by {OFFLINE_ENV}.");
    }
    if let Some(problem) = &status.problem {
        println!(
            "The privacy settings could not be read, so offline mode is on until they are saved again: {problem}\nSaving one of them sets the other to its default: offline mode off, or showing the first AI request of each session."
        );
    }
    println!("\nFeatures that can contact a host:");
    for feature in offered_features() {
        let info = describe(feature);
        println!("\n{}", info.name.fallback());
        println!(
            "  Host:    {}",
            info.hosts.unwrap_or("from your settings or data")
        );
        println!("  Sends:   {}", info.sends.fallback());
        println!("  Offline: {}", offline_text(feature).fallback());
    }
    println!("\nOffline mode: {}", offline_limits().fallback());
    println!("AI requests: {}", preview_limits().fallback());
    println!("\nThe Privacy page in the app also shows which are on, and what was sent.");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_named_settings_change() {
        let now = Policy {
            offline: false,
            ai_preview: AiPreview::All,
        };
        let args = |offline: Option<&str>, preview: Option<&str>| Args {
            offline: offline.map(str::to_string),
            ai_preview: preview.map(str::to_string),
            yes: false,
        };
        let changed = |args: Args| {
            let mut policy = now;
            apply(&args, &mut policy);
            policy
        };
        let offline = changed(args(Some("on"), None));
        assert_eq!(
            (offline.offline, offline.ai_preview),
            (true, AiPreview::All)
        );
        let preview = changed(args(None, Some("never")));
        assert_eq!(
            (preview.offline, preview.ai_preview),
            (false, AiPreview::Never)
        );
    }
}
