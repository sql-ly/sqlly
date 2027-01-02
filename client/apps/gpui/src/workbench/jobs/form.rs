//! The add-a-job form as a command line.

/// The filled-in form, apart from the controls.
#[derive(Default)]
pub(super) struct Form {
    pub name: String,
    pub connection: String,
    pub database: String,
    pub work: &'static str,
    pub source: String,
    /// A command another tool handed over, in place of the work picked here.
    /// It names its own connection.
    pub command: Vec<String>,
    pub output: String,
    pub when: String,
    pub cron: String,
    pub send_to: Vec<String>,
}

impl Form {
    /// The `jobs add` that saves it; `None` while something is missing.
    pub fn args(self) -> Option<Vec<String>> {
        if !self.command.is_empty() {
            return self.command_args();
        }
        let writes_file = matches!(self.work, "csv" | "excel" | "parquet" | "dump");
        let missing = self.name.is_empty()
            || self.connection.is_empty()
            || (self.work != "dump" && self.source.is_empty())
            || (writes_file && self.output.is_empty())
            || (self.work == "dump" && self.database.is_empty());
        if missing {
            return None;
        }
        // `--name=value`, so a value that starts with a dash stays a value.
        let mut args = vec![
            "add".to_string(),
            self.name,
            std::format!("--connection={}", self.connection),
        ];
        let mut push = |flag: &str, value: &str| {
            if !value.is_empty() {
                args.push(std::format!("--{flag}={value}"));
            }
        };
        push("database", &self.database);
        match self.work {
            "script" => push("script", &self.source),
            "dump" => {}
            _ => {
                push("sql", &self.source);
                push("when", &self.when);
            }
        }
        if writes_file {
            push("output", &self.output);
            if self.work != "dump" {
                push("export", self.work);
            }
        }
        push("cron", &self.cron);
        for channel in &self.send_to {
            push("deliver", channel);
        }
        if self.work == "dump" {
            args.push("--dump".into());
        }
        Some(args)
    }

    fn command_args(self) -> Option<Vec<String>> {
        if self.name.is_empty() {
            return None;
        }
        let mut args = vec!["add".to_string(), self.name];
        if !self.cron.is_empty() {
            args.push(std::format!("--cron={}", self.cron));
        }
        args.extend(self.send_to.iter().map(|to| std::format!("--deliver={to}")));
        args.push("--".into());
        args.extend(self.command);
        Some(args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(work: &'static str) -> Form {
        Form {
            name: "late".into(),
            connection: "Dev".into(),
            work,
            source: "--x\nselect 1".into(),
            ..Form::default()
        }
    }

    #[test]
    fn the_form_becomes_a_command_only_when_it_is_complete() {
        let args = form("read").args().unwrap();
        assert_eq!(args[..2], ["add", "late"]);
        assert!(args.contains(&"--sql=--x\nselect 1".to_string()));
        assert!(!args.iter().any(|arg| arg.starts_with("--when")));
        assert!(form("csv").args().is_none(), "no output");
        assert!(form("dump").args().is_none(), "no database");
        let dump = Form {
            database: "shop".into(),
            output: "a.sql".into(),
            ..form("dump")
        };
        let args = dump.args().unwrap();
        assert!(args.contains(&"--dump".to_string()));
        assert!(!args.iter().any(|arg| arg.starts_with("--sql")));
    }

    #[test]
    fn a_command_handed_over_is_saved_as_it_was_given() {
        let handed = Form {
            name: "shop-drift".into(),
            command: vec!["drift".into(), "check".into(), "db/schema.json".into()],
            cron: "0 7 * * *".into(),
            send_to: vec!["ops".into()],
            work: "read",
            source: "left over".into(),
            ..Form::default()
        };
        assert_eq!(
            handed.args().unwrap(),
            [
                "add",
                "shop-drift",
                "--cron=0 7 * * *",
                "--deliver=ops",
                "--",
                "drift",
                "check",
                "db/schema.json",
            ]
        );
        let unnamed = Form {
            command: vec!["doctor".into()],
            ..Form::default()
        };
        assert!(unnamed.args().is_none());
    }
}
