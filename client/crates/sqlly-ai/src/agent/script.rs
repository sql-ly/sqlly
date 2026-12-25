//! The frame every SQL Agent script with more than one change runs in: one
//! transaction that is rolled back whole when any part is refused.

/// Which job a script changes. Names can be changed and used again, so a
/// script made for a job the user picked holds that job's id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKey<'a> {
    Id(&'a str),
    Name(&'a str),
}

impl JobKey<'_> {
    /// `@job_id = N'…'` or `@job_name = N'…'`, as every msdb job procedure
    /// takes it.
    pub fn argument(self) -> String {
        match self {
            JobKey::Id(id) => format!("@job_id = {}", quote_literal(id)),
            JobKey::Name(name) => format!("@job_name = {}", quote_literal(name)),
        }
    }
}

/// What a step script expects to find in the job. The step numbers in a
/// script are only right for the steps the user was looking at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpectedSteps {
    /// How many steps the job has; `None` when that does not matter.
    pub count: Option<usize>,
    /// Step numbers with the names they must have.
    pub names: Vec<(i32, String)>,
}

pub(crate) fn quote_literal(value: &str) -> String {
    format!("N'{}'", value.replace('\'', "''"))
}

/// Statements that take effect together or not at all.
#[derive(Default)]
pub(crate) struct AgentScript {
    declarations: Vec<&'static str>,
    body: String,
}

impl AgentScript {
    pub fn new() -> Self {
        Self::default()
    }

    /// Declare a variable, such as `@job_id uniqueidentifier`.
    pub fn declare(&mut self, declaration: &'static str) -> &mut Self {
        self.declarations.push(declaration);
        self
    }

    /// Call `msdb.dbo.<call>`. msdb's procedures raise an error and also
    /// return non-zero; either one stops the script.
    pub fn call(&mut self, call: &str) -> &mut Self {
        self.body.push_str(&format!(
            "    EXEC @result = msdb.dbo.{call};\n    \
             IF @result <> 0 BEGIN; THROW 50000, N'SQL Server Agent refused the change. Nothing was changed.', 1; END;\n"
        ));
        self
    }

    /// Stop unless the job still has the steps the script was made for.
    pub fn expect_steps(&mut self, job: JobKey<'_>, expected: &ExpectedSteps) -> &mut Self {
        let mut wrong: Vec<String> = Vec::new();
        if let Some(count) = expected.count {
            wrong.push(format!("(SELECT COUNT(*) FROM @steps) <> {count}"));
        }
        let mut names = expected.names.clone();
        names.sort();
        names.dedup();
        wrong.extend(names.iter().map(|(id, name)| {
            format!(
                "NOT EXISTS (SELECT 1 FROM @steps WHERE step_id = {id} AND step_name = {})",
                quote_literal(name)
            )
        }));
        if wrong.is_empty() {
            return self;
        }
        // Logins with only a SQLAgent role may not read msdb's tables, so the
        // steps come from the procedure.
        self.body.push_str(&format!(
            "    DECLARE @steps TABLE (step_id int, step_name sysname, subsystem nvarchar(40), command nvarchar(max), \
             flags int, cmdexec_success_code int, on_success_action int, on_success_step_id int, on_fail_action int, \
             on_fail_step_id int, server sysname NULL, database_name sysname NULL, database_user_name sysname NULL, \
             retry_attempts int, retry_interval int, os_run_priority int, output_file_name nvarchar(200) NULL, \
             last_run_outcome int, last_run_duration int, last_run_retries int, last_run_date int, last_run_time int, \
             proxy_id int NULL);\n    \
             INSERT INTO @steps EXEC msdb.dbo.sp_help_jobstep {};\n    \
             IF {}\n    BEGIN;\n        \
             THROW 50000, N'The steps of this job are not the ones this script was made for. Nothing was changed. Refresh the steps and script it again.', 1;\n    \
             END;\n",
            job.argument(),
            wrong.join("\n        OR ")
        ));
        self
    }

    /// A failure rolls back everything, so the script refuses to start inside
    /// a transaction that is not its own. That refusal is a RAISERROR ahead of
    /// XACT_ABORT, since THROW could end the open transaction, and an ELSE, so
    /// it holds however the text is cut into batches.
    ///
    /// With IMPLICIT_TRANSACTIONS on, BEGIN TRANSACTION opens two levels; both
    /// are the script's own, and both are committed.
    pub fn finish(&self) -> String {
        let mut declarations = vec!["@result int"];
        declarations.extend(&self.declarations);
        format!(
            "IF @@TRANCOUNT > 0\n    \
             RAISERROR(N'This connection has an open transaction, which this script would undo if it failed. Commit it or roll it back, then run the script again. Nothing was changed.', 16, 1);\n\
             ELSE\nBEGIN\n\
             SET XACT_ABORT ON;\n\
             BEGIN TRY\n    \
             BEGIN TRANSACTION;\n    \
             DECLARE {};\n\
             {}    \
             WHILE @@TRANCOUNT > 0 COMMIT TRANSACTION;\n\
             END TRY\n\
             BEGIN CATCH\n    \
             IF XACT_STATE() <> 0 ROLLBACK TRANSACTION;\n    \
             THROW;\n\
             END CATCH;\nEND;",
            declarations.join(", "),
            self.body
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_rolls_back_whole_and_reports_the_error() {
        let mut script = AgentScript::new();
        script
            .declare("@job_id uniqueidentifier")
            .call("sp_add_job @job_name = N'J', @job_id = @job_id OUTPUT")
            .call("sp_add_jobserver @job_id = @job_id");
        let sql = script.finish();
        let refused = sql.find("IF @@TRANCOUNT > 0\n    RAISERROR(").unwrap();
        assert_eq!(refused, 0, "{sql}");
        assert!(
            sql.contains("ELSE\nBEGIN\nSET XACT_ABORT ON;\nBEGIN TRY\n    BEGIN TRANSACTION;\n"),
            "{sql}"
        );
        assert!(sql.contains("DECLARE @result int, @job_id uniqueidentifier;"));
        assert_eq!(sql.matches("IF @result <> 0").count(), 2);
        assert!(sql.ends_with(
            "    WHILE @@TRANCOUNT > 0 COMMIT TRANSACTION;\nEND TRY\nBEGIN CATCH\n    IF XACT_STATE() <> 0 ROLLBACK TRANSACTION;\n    THROW;\nEND CATCH;\nEND;"
        ), "{sql}");
    }

    #[test]
    fn steps_are_checked_by_number_and_name() {
        let mut script = AgentScript::new();
        script.expect_steps(
            JobKey::Id("a'b"),
            &ExpectedSteps {
                count: Some(3),
                names: vec![(2, "O'Brien".into()), (2, "O'Brien".into())],
            },
        );
        let sql = script.finish();
        assert!(sql.contains("sp_help_jobstep @job_id = N'a''b';"), "{sql}");
        assert!(sql.contains("COUNT(*) FROM @steps) <> 3"), "{sql}");
        assert_eq!(sql.matches("step_name = N'O''Brien'").count(), 1, "{sql}");
        let mut nothing = AgentScript::new();
        nothing.expect_steps(JobKey::Name("J"), &ExpectedSteps::default());
        assert!(!nothing.finish().contains("sp_help_jobstep"));
    }
}
