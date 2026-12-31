//! The schema of the sample tenant's warehouse, for the Schema section in
//! sample mode and for `--sample`. Written as scripts, so it goes through the
//! same reader as real ones.

use super::catalog::Catalog;
use super::parse::parse_script;
use super::script::TableRows;

/// The sample warehouse as it is in Dev.
pub const DEV: &str = "\
CREATE TABLE dbo.DimCustomer (
    CustomerKey int NOT NULL,
    CustomerName varchar(100) NULL,
    Region varchar(40) NULL,
    SignedUp date NULL
);
GO
CREATE TABLE dbo.DimProduct (
    ProductKey int NOT NULL,
    ProductName varchar(120) NOT NULL,
    ListPrice decimal(12,4) NULL
);
GO
CREATE TABLE sales.FactSales (
    SaleId bigint IDENTITY NOT NULL,
    CustomerKey int NOT NULL,
    ProductKey int NOT NULL,
    SoldAt datetime2(6) NOT NULL,
    Quantity int NOT NULL,
    Amount decimal(18,2) NOT NULL,
    Channel varchar(20) NULL
) WITH (CLUSTER BY (SoldAt));
GO
CREATE TABLE dbo.StagingOrders (
    Payload varchar(max) NULL,
    LoadedAt datetime2(3) NULL
);
GO
ALTER TABLE dbo.DimCustomer ADD CONSTRAINT PK_DimCustomer PRIMARY KEY NONCLUSTERED (CustomerKey) NOT ENFORCED;
ALTER TABLE dbo.DimProduct ADD CONSTRAINT PK_DimProduct PRIMARY KEY NONCLUSTERED (ProductKey) NOT ENFORCED;
ALTER TABLE sales.FactSales ADD CONSTRAINT PK_FactSales PRIMARY KEY NONCLUSTERED (SaleId) NOT ENFORCED;
ALTER TABLE sales.FactSales ADD CONSTRAINT FK_FactSales_Customer FOREIGN KEY (CustomerKey) REFERENCES dbo.DimCustomer (CustomerKey) NOT ENFORCED;
GO
CREATE VIEW sales.SalesByRegion AS
SELECT c.Region, SUM(f.Amount) AS Amount
FROM sales.FactSales AS f
JOIN dbo.DimCustomer AS c ON c.CustomerKey = f.CustomerKey
GROUP BY c.Region;
GO
CREATE VIEW sales.TopRegions AS
SELECT TOP (3) Region, Amount FROM sales.SalesByRegion ORDER BY Amount DESC;
GO
CREATE PROCEDURE sales.LoadSales AS
BEGIN
    INSERT INTO sales.FactSales (CustomerKey, ProductKey, SoldAt, Quantity, Amount)
    SELECT CustomerKey, ProductKey, SoldAt, Quantity, Amount
    FROM GoldLakehouse.dbo.orders_clean;
    DELETE FROM dbo.StagingOrders;
END
";

/// An older copy to compare with: a narrower price, one column and one view
/// less, and a table Dev no longer has.
pub const TEST: &str = "\
CREATE TABLE dbo.DimCustomer (
    CustomerKey int NOT NULL,
    CustomerName varchar(60) NULL,
    Region varchar(40) NULL,
    LoyaltyTier varchar(10) NULL,
    SignedUp date NULL
);
GO
CREATE TABLE dbo.DimProduct (
    ProductKey int NOT NULL,
    ProductName varchar(120) NULL,
    ListPrice decimal(10,2) NULL
);
GO
CREATE TABLE sales.FactSales (
    SaleId bigint IDENTITY NOT NULL,
    CustomerKey int NOT NULL,
    ProductKey int NOT NULL,
    SoldAt datetime2(6) NOT NULL,
    Quantity int NOT NULL,
    Amount decimal(18,2) NOT NULL
) WITH (CLUSTER BY (SoldAt));
GO
CREATE TABLE dbo.OldOrders (OrderId int NULL);
GO
ALTER TABLE dbo.DimCustomer ADD CONSTRAINT PK_DimCustomer PRIMARY KEY NONCLUSTERED (CustomerKey) NOT ENFORCED;
ALTER TABLE sales.FactSales ADD CONSTRAINT PK_FactSales PRIMARY KEY NONCLUSTERED (SaleId) NOT ENFORCED;
GO
CREATE VIEW sales.SalesByRegion AS
SELECT c.Region, SUM(f.Amount) AS Amount, COUNT(*) AS Sales
FROM sales.FactSales AS f
JOIN dbo.DimCustomer AS c ON c.CustomerKey = f.CustomerKey
GROUP BY c.Region;
";

/// A SQL Server script for the Migration view.
pub const SQL_SERVER: &str = "\
CREATE TABLE dbo.Invoice (
    InvoiceId int IDENTITY(1000,1) NOT NULL PRIMARY KEY CLUSTERED,
    Customer nvarchar(80) NOT NULL,
    Notes nvarchar(max) NULL,
    Total money NOT NULL DEFAULT ((0)),
    Tax AS (Total * 0.2),
    IssuedAt datetimeoffset(7) NOT NULL,
    PaidAt datetime NULL,
    Status tinyint NOT NULL CHECK (Status < 5),
    Extra xml NULL
);
GO
CREATE NONCLUSTERED INDEX IX_Invoice_Customer ON dbo.Invoice (Customer);
GO
CREATE SEQUENCE dbo.InvoiceNumber START WITH 1;
GO
CREATE TRIGGER dbo.InvoiceAudit ON dbo.Invoice AFTER UPDATE AS
INSERT INTO dbo.Audit (Note) VALUES ('changed');
GO
CREATE VIEW dbo.OpenInvoices AS
SELECT InvoiceId, Customer, Total FROM dbo.Invoice WHERE PaidAt IS NULL;
";

pub fn dev() -> Catalog {
    parse_script(DEV).catalog
}

pub fn test() -> Catalog {
    parse_script(TEST).catalog
}

/// A few rows for the data part of the script.
pub fn rows() -> Vec<TableRows> {
    let row = |cells: [&str; 4]| -> Vec<Option<String>> {
        cells.iter().map(|c| Some(c.to_string())).collect()
    };
    vec![TableRows {
        schema: "dbo".into(),
        table: "DimCustomer".into(),
        rows: vec![
            row(["1", "Larkspur Foods", "North", "2025-03-02"]),
            row(["2", "O'Hara Tools", "West", "2026-01-15"]),
        ],
        cut_off: false,
        error: None,
    }]
}

/// Sample answers for [`super::checks`]: one finding, the rest pass.
pub fn check_count(check: &super::checks::Check) -> i64 {
    match check.kind {
        super::checks::CheckKind::OrphanedRows => 12,
        super::checks::CheckKind::DuplicateKey if check.table == "dbo.DimProduct" => 2,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::super::compare::{Effect, compare};
    use super::super::script::type_problem;
    use super::*;

    #[test]
    fn the_sample_is_a_valid_warehouse_with_something_to_show() {
        for c in [dev(), test()] {
            for column in c.tables.iter().flat_map(|t| &t.columns) {
                assert_eq!(type_problem(&column.ty), None, "{}", column.name);
            }
        }
        let changes = compare(&dev(), &test());
        for effect in [
            Effect::LosesData,
            Effect::RebuildsTable,
            Effect::CanBreakCallers,
            Effect::ChangesDefinition,
            Effect::AddsOnly,
        ] {
            assert!(changes.iter().any(|c| c.effect == effect), "{effect:?}");
        }
    }
}
