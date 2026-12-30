//! The engines Masked Copy supports, and the few spellings that differ.

use sqlly_core::{CellValue, ConnectionKind, DatabaseType};

use crate::dump_render::sql_literal_for;

use super::schema::{Column, TableId, TypeClass};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CopyEngine {
    SqlServer,
    Postgres,
    MySql,
    Sqlite,
}

impl CopyEngine {
    /// `None` for engines the load cannot be made safe on: CockroachDB has no
    /// deferrable constraints, TiDB and PlanetScale do not enforce or allow
    /// foreign keys the same way, and the rest have other wire protocols.
    pub fn for_database(db: DatabaseType) -> Option<Self> {
        use DatabaseType::*;
        match db {
            CockroachDb | YugabyteDb | WarehousePg | PlanetScale | TiDb => None,
            _ => match db.connection_kind() {
                ConnectionKind::Tds => Some(Self::SqlServer),
                ConnectionKind::PostgresWire => Some(Self::Postgres),
                ConnectionKind::MySqlWire => Some(Self::MySql),
                ConnectionKind::SqliteFile => Some(Self::Sqlite),
                _ => None,
            },
        }
    }

    /// The stable name written in plan files.
    pub fn plan_name(self) -> &'static str {
        match self {
            Self::SqlServer => "sqlserver",
            Self::Postgres => "postgresql",
            Self::MySql => "mysql",
            Self::Sqlite => "sqlite",
        }
    }

    pub fn from_plan_name(name: &str) -> Option<Self> {
        [Self::SqlServer, Self::Postgres, Self::MySql, Self::Sqlite]
            .into_iter()
            .find(|engine| engine.plan_name() == name)
    }

    pub fn database_type(self) -> DatabaseType {
        match self {
            Self::SqlServer => DatabaseType::SqlServer,
            Self::Postgres => DatabaseType::Postgres,
            Self::MySql => DatabaseType::MySql,
            Self::Sqlite => DatabaseType::Sqlite,
        }
    }

    pub fn quote(self, identifier: &str) -> String {
        self.database_type().quote_identifier(identifier)
    }

    pub fn table(self, id: &TableId) -> String {
        if id.schema.is_empty() {
            self.quote(&id.name)
        } else {
            format!("{}.{}", self.quote(&id.schema), self.quote(&id.name))
        }
    }

    pub fn literal(self, value: &CellValue) -> String {
        let literal = sql_literal_for(self.database_type(), value);
        if self == Self::MySql && matches!(value, CellValue::String(_)) {
            // The mysql client changes line ends and stops at a zero byte.
            return literal
                .replace('\n', "\\n")
                .replace('\r', "\\r")
                .replace('\0', "\\0")
                .replace('\u{1a}', "\\Z");
        }
        literal
    }

    /// A literal compared with `column`. SQL Server turns a `varchar` column
    /// into `nvarchar` when the other side is `N'…'`, which skips its index,
    /// so plain ASCII keys drop the prefix there.
    pub fn key_literal(self, column: &Column, value: &CellValue) -> String {
        let literal = self.literal(value);
        if self == Self::SqlServer
            && matches!(column.base_type(), "varchar" | "char" | "text")
            && literal.is_ascii()
            && let Some(plain) = literal.strip_prefix('N')
        {
            return plain.to_string();
        }
        literal
    }

    /// How a column is read so that its value survives as a literal: types the
    /// driver has no lossless form for come back as the engine's own text.
    pub fn read_expression(self, column: &Column) -> String {
        let name = self.quote(&column.name);
        match self {
            Self::Postgres => match column.base_type() {
                "smallint" | "integer" | "bigint" | "boolean" | "bytea" | "text"
                | "character varying" | "character" | "uuid" => name,
                _ => format!("{name}::text"),
            },
            Self::SqlServer => match column.base_type() {
                "datetime" | "smalldatetime" | "datetime2" => {
                    format!("CONVERT(varchar(33), {name}, 126)")
                }
                "datetimeoffset" | "date" | "time" => {
                    format!("CONVERT(varchar(40), {name}, 121)")
                }
                "money" | "smallmoney" => format!("CONVERT(varchar(40), {name}, 2)"),
                "decimal" | "numeric" => format!("CONVERT(varchar(60), {name})"),
                "xml" | "json" => format!("CONVERT(nvarchar(max), {name})"),
                "text" => format!("CONVERT(varchar(max), {name})"),
                "ntext" => format!("CONVERT(nvarchar(max), {name})"),
                "image" | "hierarchyid" => format!("CONVERT(varbinary(max), {name})"),
                "geography" | "geometry" => format!("{name}.Serialize()"),
                _ => name,
            },
            Self::MySql => match column.class {
                TypeClass::Date | TypeClass::DateTime | TypeClass::Time | TypeClass::Json => {
                    format!("CAST({name} AS CHAR)")
                }
                // The server rounds a FLOAT to six digits when it prints one, so
                // the copy would differ and a FLOAT key would not be found again.
                TypeClass::Float if column.base_type() == "float" => format!("({name} + 0e0)"),
                _ => name,
            },
            Self::Sqlite => name,
        }
    }

    /// Whether masked text in this column can be written back at all.
    pub fn can_read(self, column: &Column) -> bool {
        // "clr type" is what the column list says for a type that the login
        // cannot see.
        !(self == Self::SqlServer && matches!(column.base_type(), "sql_variant" | "clr type"))
    }

    /// Rows per `INSERT`. SQL Server allows 1,000 in one `VALUES` list.
    pub fn insert_rows(self) -> usize {
        match self {
            Self::Sqlite => 200,
            _ => 500,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engines_without_a_safe_load_are_left_out() {
        assert_eq!(
            CopyEngine::for_database(DatabaseType::AzureSqlDatabase),
            Some(CopyEngine::SqlServer)
        );
        assert_eq!(
            CopyEngine::for_database(DatabaseType::Supabase),
            Some(CopyEngine::Postgres)
        );
        for db in [
            DatabaseType::CockroachDb,
            DatabaseType::PlanetScale,
            DatabaseType::TiDb,
            DatabaseType::Oracle,
            DatabaseType::Redis,
        ] {
            assert_eq!(CopyEngine::for_database(db), None, "{db:?}");
        }
    }

    #[test]
    fn plan_names_round_trip() {
        for engine in [
            CopyEngine::SqlServer,
            CopyEngine::Postgres,
            CopyEngine::MySql,
            CopyEngine::Sqlite,
        ] {
            assert_eq!(CopyEngine::from_plan_name(engine.plan_name()), Some(engine));
        }
    }

    #[test]
    fn varchar_keys_keep_their_index_on_sql_server() {
        let mut column = Column::new("code", "varchar", TypeClass::Text);
        let value = CellValue::String("A1".into());
        assert_eq!(CopyEngine::SqlServer.key_literal(&column, &value), "'A1'");
        assert_eq!(
            CopyEngine::SqlServer.key_literal(&column, &CellValue::String("é".into())),
            "N'é'"
        );
        column.sql_type = "nvarchar".into();
        assert_eq!(CopyEngine::SqlServer.key_literal(&column, &value), "N'A1'");
    }
}
