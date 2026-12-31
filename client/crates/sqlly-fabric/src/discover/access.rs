//! What a SQL connection to an item may change. Fabric decides this per item
//! type, not per connection: the same host serves a warehouse that takes
//! writes and a lakehouse endpoint that does not.
//!
//! Sources: <https://learn.microsoft.com/en-us/fabric/data-warehouse/data-warehousing>
//! (the SQL analytics endpoint is read-only over Delta tables, but views,
//! functions, procedures and permissions can be created) and
//! <https://learn.microsoft.com/en-us/fabric/data-warehouse/warehouse-snapshot>.

use crate::model::ItemType;

/// API name of a warehouse snapshot, which the shared [`ItemType`] keeps as
/// [`ItemType::Other`].
pub const WAREHOUSE_SNAPSHOT: &str = "WarehouseSnapshot";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteSupport {
    /// Tables can be changed with T-SQL, given permission.
    ReadWrite,
    /// Table data is read-only; views, functions, procedures and
    /// permissions can still be created.
    TablesReadOnly,
    /// Nothing can be changed.
    ReadOnly,
    /// Changed with KQL management commands, not T-SQL.
    Kql,
}

impl WriteSupport {
    pub fn as_str(self) -> &'static str {
        match self {
            WriteSupport::ReadWrite => "read_write",
            WriteSupport::TablesReadOnly => "tables_read_only",
            WriteSupport::ReadOnly => "read_only",
            WriteSupport::Kql => "kql",
        }
    }
}

pub fn is_warehouse_snapshot(item_type: &ItemType) -> bool {
    matches!(item_type, ItemType::Other(name) if name == WAREHOUSE_SNAPSHOT)
}

/// `None` for an item type SQLLY cannot connect to.
pub fn write_support(item_type: &ItemType) -> Option<WriteSupport> {
    match item_type {
        ItemType::Warehouse | ItemType::SqlDatabase => Some(WriteSupport::ReadWrite),
        ItemType::Lakehouse | ItemType::SqlEndpoint | ItemType::MirroredDatabase => {
            Some(WriteSupport::TablesReadOnly)
        }
        ItemType::Eventhouse | ItemType::KqlDatabase => Some(WriteSupport::Kql),
        other if is_warehouse_snapshot(other) => Some(WriteSupport::ReadOnly),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_support_follows_the_item_type() {
        let of = |t: &str| write_support(&ItemType::from_api(t));
        assert_eq!(of("Warehouse"), Some(WriteSupport::ReadWrite));
        assert_eq!(of("SQLDatabase"), Some(WriteSupport::ReadWrite));
        assert_eq!(of("Lakehouse"), Some(WriteSupport::TablesReadOnly));
        assert_eq!(of("SQLEndpoint"), Some(WriteSupport::TablesReadOnly));
        assert_eq!(of("MirroredDatabase"), Some(WriteSupport::TablesReadOnly));
        assert_eq!(of("WarehouseSnapshot"), Some(WriteSupport::ReadOnly));
        assert_eq!(of("KQLDatabase"), Some(WriteSupport::Kql));
        assert_eq!(of("Notebook"), None);
    }
}
