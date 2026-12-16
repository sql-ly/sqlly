//! Dataset D: a small synthetic support/customer/product database for the
//! relational-to-vector demo (spec section 10). Deterministic for a given
//! ticket count. Everything here is std-only on purpose: the
//! `sqlly-lance` example `generate-relational-demo` includes this file by
//! path, so the generator and the acceptance tests share one data source.
//!
//! The SQL is SQLite. The same tables are easy to recreate on SQL Server or
//! PostgreSQL, but the statements here are not claimed to run unchanged there.

pub const DATASET_D_SEED: u64 = 0x5351_4c4c_595f_4444;
pub const DEFAULT_TICKETS: usize = 120;
pub const MIN_TICKETS: usize = 12;
pub const MAX_TICKETS: usize = 100_000;
pub const CUSTOMERS: usize = 24;
pub const TABLE: &str = "support_chunks";

/// Tickets `update_sql` rewrites, and the one it deletes.
pub const UPDATED_TICKET_IDS: [&str; 2] = ["TCK-00003", "TCK-00007"];
pub const DELETED_TICKET_IDS: [&str; 1] = ["TCK-00011"];

/// Columns that look secret; the demo pipeline never maps them and the
/// acceptance tests check they are refused unless approved.
pub const SECRET_COLUMNS: [(&str, &str); 2] =
    [("customers", "api_token"), ("customers", "password_hash")];

/// Approved query: stable ticket ids, text and the documented metadata.
pub const SOURCE_QUERY: &str = "SELECT t.ticket_id, t.subject, t.body, t.status, t.priority, t.updated_at, c.region, c.tier, p.name AS product_name, p.category FROM tickets t JOIN customers c ON c.customer_id = t.customer_id JOIN products p ON p.product_id = t.product_id ORDER BY t.ticket_id";

/// Current operational fields a retrieval hit may be joined with.
pub const OPERATIONAL_QUERY: &str = "SELECT t.ticket_id, t.status, t.priority, c.name AS customer_name, c.tier FROM tickets t JOIN customers c ON c.customer_id = t.customer_id";
pub const OPERATIONAL_FIELDS: [&str; 4] = ["status", "priority", "customer_name", "tier"];

/// Destination columns, in order. `lineage::chunk_columns` must match.
pub const EXPECTED_CHUNK_COLUMNS: [&str; 18] = [
    "chunk_id",
    "source_id",
    "chunk_ordinal",
    "text",
    "token_estimate",
    "start_offset",
    "end_offset",
    "section",
    "metadata_json",
    "content_hash",
    "chunking_config_hash",
    "source_timestamp",
    "embedding_provider",
    "embedding_model",
    "embedding_revision",
    "pipeline_run_id",
    "lineage_key",
    "vector",
];

pub const METADATA_COLUMNS: [&str; 6] = [
    "status",
    "priority",
    "region",
    "tier",
    "product_name",
    "category",
];

pub struct Customer {
    pub customer_id: String,
    pub name: String,
    pub region: &'static str,
    pub tier: &'static str,
    pub email: String,
    pub api_token: String,
    pub password_hash: String,
}

pub struct Product {
    pub product_id: &'static str,
    pub name: &'static str,
    pub category: &'static str,
    pub description: &'static str,
}

pub struct Ticket {
    pub ticket_id: String,
    pub customer_id: String,
    pub product_id: &'static str,
    pub subject: String,
    pub body: String,
    pub status: &'static str,
    pub priority: &'static str,
    pub updated_at: String,
}

pub struct DatasetD {
    pub customers: Vec<Customer>,
    pub products: Vec<Product>,
    pub tickets: Vec<Ticket>,
}

const PRODUCTS: [(&str, &str, &str, &str); 6] = [
    (
        "PRD-01",
        "Acme Router X2",
        "networking",
        "Dual-band office router with VPN support",
    ),
    (
        "PRD-02",
        "Acme Label Printer",
        "hardware",
        "Thermal label printer for warehouses",
    ),
    (
        "PRD-03",
        "Acme Sync",
        "software",
        "File sync client for Windows, macOS and Linux",
    ),
    (
        "PRD-04",
        "Acme Billing Portal",
        "billing",
        "Self-service invoices, plans and payment methods",
    ),
    (
        "PRD-05",
        "Acme Badge Reader",
        "hardware",
        "NFC door badge reader with offline cache",
    ),
    (
        "PRD-06",
        "Acme Identity",
        "software",
        "Single sign-on and multi-factor login",
    ),
];

/// (subject, error code, symptom, resolution) per product.
const ISSUES: [(&str, &str, &str, &str); 6] = [
    (
        "VPN tunnel drops every hour",
        "E-4012",
        "The VPN tunnel disconnects after the rekey interval and clients must reconnect by hand.",
        "Set the IKE lifetime to match the peer and update firmware to 2.8.1.",
    ),
    (
        "Labels print blank",
        "E-2207",
        "Thermal labels feed through but come out blank after the roll is replaced.",
        "Re-seat the ribbon, run the media calibration and disable direct thermal mode.",
    ),
    (
        "Sync stuck at 99 percent",
        "E-3301",
        "The sync client stalls on a locked file and never finishes the pass.",
        "Close the program holding the lock or add the file to the exclusion list.",
    ),
    (
        "Invoice shows wrong VAT",
        "E-5120",
        "The invoice applies the default VAT rate instead of the reverse-charge rule.",
        "Add the customer's VAT ID in the billing portal and regenerate the invoice.",
    ),
    (
        "Badge reader rejects valid badges",
        "E-6004",
        "Valid badges are rejected while the reader is offline because the cache expired.",
        "Extend the offline cache window and resync the reader with the controller.",
    ),
    (
        "MFA codes not accepted",
        "E-7031",
        "Time-based codes fail because the phone clock drifted more than thirty seconds.",
        "Enable automatic time on the phone or resync the authenticator token.",
    ),
];

const REGIONS: [&str; 3] = ["eu", "us", "apac"];
const TIERS: [&str; 3] = ["free", "pro", "enterprise"];
const STATUSES: [&str; 3] = ["open", "pending", "resolved"];
const PRIORITIES: [&str; 3] = ["low", "normal", "high"];

fn splitmix64(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

pub fn generate(tickets: usize) -> DatasetD {
    let tickets = tickets.clamp(MIN_TICKETS, MAX_TICKETS);
    let products = PRODUCTS
        .iter()
        .map(|&(product_id, name, category, description)| Product {
            product_id,
            name,
            category,
            description,
        })
        .collect();
    let customers = (0..CUSTOMERS)
        .map(|index| {
            let random = splitmix64(DATASET_D_SEED ^ index as u64);
            Customer {
                customer_id: format!("CUS-{:03}", index + 1),
                name: format!("Customer {:03}", index + 1),
                region: REGIONS[index % REGIONS.len()],
                tier: TIERS[(index / 3) % TIERS.len()],
                email: format!("customer{:03}@example.invalid", index + 1),
                api_token: format!("tok_synthetic_{random:016x}"),
                password_hash: format!("synthetic$argon2${:016x}", splitmix64(random)),
            }
        })
        .collect();
    let tickets = (0..tickets)
        .map(|index| {
            let random = splitmix64(DATASET_D_SEED.rotate_left(7) ^ index as u64);
            let product = (random % PRODUCTS.len() as u64) as usize;
            let (subject, code, symptom, resolution) = ISSUES[product];
            let customer = (random >> 8) as usize % CUSTOMERS;
            // Every fourth ticket is a longer Markdown write-up so heading-aware
            // chunking has sections to respect.
            let body = if index % 4 == 0 {
                format!(
                    "# Report\nCustomer reports error {code} on {name}. {symptom}\n\n## Steps tried\nRestarted the device, collected logs and confirmed the error {code} repeats within the hour.\n\n## Resolution\n{resolution}",
                    name = PRODUCTS[product].1
                )
            } else {
                format!("Error {code}. {symptom} Suggested fix: {resolution}")
            };
            Ticket {
                ticket_id: format!("TCK-{:05}", index + 1),
                customer_id: format!("CUS-{:03}", customer + 1),
                product_id: PRODUCTS[product].0,
                subject: format!("{subject} ({code})"),
                body,
                status: STATUSES[(random >> 16) as usize % STATUSES.len()],
                priority: PRIORITIES[(random >> 24) as usize % PRIORITIES.len()],
                updated_at: format!(
                    "2026-11-{:02}T{:02}:{:02}:00Z",
                    1 + index % 28,
                    (random >> 32) % 24,
                    (random >> 40) % 60
                ),
            }
        })
        .collect();
    DatasetD {
        customers,
        products,
        tickets,
    }
}

pub fn sql_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

pub const SCHEMA_SQL: &str = "CREATE TABLE customers (customer_id TEXT PRIMARY KEY, name TEXT NOT NULL, region TEXT NOT NULL, tier TEXT NOT NULL, email TEXT NOT NULL, api_token TEXT NOT NULL, password_hash TEXT NOT NULL);\nCREATE TABLE products (product_id TEXT PRIMARY KEY, name TEXT NOT NULL, category TEXT NOT NULL, description TEXT NOT NULL);\nCREATE TABLE tickets (ticket_id TEXT PRIMARY KEY, customer_id TEXT NOT NULL REFERENCES customers(customer_id), product_id TEXT NOT NULL REFERENCES products(product_id), subject TEXT NOT NULL, body TEXT NOT NULL, status TEXT NOT NULL, priority TEXT NOT NULL, updated_at TEXT NOT NULL);\n";

/// Schema plus inserts, one transaction.
pub fn seed_sql(data: &DatasetD) -> String {
    let mut sql = String::from("BEGIN;\n");
    sql.push_str(SCHEMA_SQL);
    for c in &data.customers {
        sql.push_str(&format!(
            "INSERT INTO customers VALUES ({}, {}, {}, {}, {}, {}, {});\n",
            sql_literal(&c.customer_id),
            sql_literal(&c.name),
            sql_literal(c.region),
            sql_literal(c.tier),
            sql_literal(&c.email),
            sql_literal(&c.api_token),
            sql_literal(&c.password_hash)
        ));
    }
    for p in &data.products {
        sql.push_str(&format!(
            "INSERT INTO products VALUES ({}, {}, {}, {});\n",
            sql_literal(p.product_id),
            sql_literal(p.name),
            sql_literal(p.category),
            sql_literal(p.description)
        ));
    }
    for t in &data.tickets {
        sql.push_str(&format!(
            "INSERT INTO tickets VALUES ({}, {}, {}, {}, {}, {}, {}, {});\n",
            sql_literal(&t.ticket_id),
            sql_literal(&t.customer_id),
            sql_literal(t.product_id),
            sql_literal(&t.subject),
            sql_literal(&t.body),
            sql_literal(t.status),
            sql_literal(t.priority),
            sql_literal(&t.updated_at)
        ));
    }
    sql.push_str("COMMIT;\n");
    sql
}

/// The source update rehearsed in the demo: two ticket bodies change, one
/// ticket is deleted, and one ticket's status changes without touching any
/// ingested field (so it must not be reprocessed).
pub fn update_sql() -> String {
    format!(
        "BEGIN;\nUPDATE tickets SET body = body || ' Update: the customer confirmed the fix after a firmware upgrade.', updated_at = '2026-12-01T09:00:00Z' WHERE ticket_id = {first};\nUPDATE tickets SET body = 'Error E-9999. Escalated to engineering: the device reboots when the admin page opens.', updated_at = '2026-12-01T09:05:00Z' WHERE ticket_id = {second};\nDELETE FROM tickets WHERE ticket_id = {deleted};\nUPDATE customers SET email = 'changed@example.invalid' WHERE customer_id = 'CUS-001';\nCOMMIT;\n",
        first = sql_literal(UPDATED_TICKET_IDS[0]),
        second = sql_literal(UPDATED_TICKET_IDS[1]),
        deleted = sql_literal(DELETED_TICKET_IDS[0]),
    )
}

/// (table, column, type, description) for semantic metadata search.
pub fn column_descriptions() -> Vec<(
    &'static str,
    Option<&'static str>,
    &'static str,
    &'static str,
)> {
    vec![
        (
            "customers",
            None,
            "table",
            "Companies that buy Acme products and open support tickets",
        ),
        (
            "customers",
            Some("customer_id"),
            "TEXT",
            "Stable customer business identifier",
        ),
        (
            "customers",
            Some("name"),
            "TEXT",
            "Customer company display name",
        ),
        (
            "customers",
            Some("region"),
            "TEXT",
            "Geographic sales region where the customer is located",
        ),
        (
            "customers",
            Some("tier"),
            "TEXT",
            "Subscription plan level such as free, pro or enterprise",
        ),
        (
            "customers",
            Some("email"),
            "TEXT",
            "Primary contact email address",
        ),
        (
            "customers",
            Some("api_token"),
            "TEXT",
            "Credential the customer uses to call the Acme API",
        ),
        (
            "customers",
            Some("password_hash"),
            "TEXT",
            "Hashed login credential for the customer portal",
        ),
        (
            "products",
            None,
            "table",
            "Acme hardware and software products",
        ),
        ("products", Some("name"), "TEXT", "Product display name"),
        (
            "products",
            Some("category"),
            "TEXT",
            "Product family such as networking, hardware, software or billing",
        ),
        (
            "tickets",
            None,
            "table",
            "Customer support requests with problem description and resolution",
        ),
        (
            "tickets",
            Some("ticket_id"),
            "TEXT",
            "Stable support ticket business identifier",
        ),
        (
            "tickets",
            Some("subject"),
            "TEXT",
            "Short summary of the reported problem",
        ),
        (
            "tickets",
            Some("body"),
            "TEXT",
            "Full problem description, troubleshooting steps and resolution notes",
        ),
        (
            "tickets",
            Some("status"),
            "TEXT",
            "Workflow state: open, pending or resolved",
        ),
        (
            "tickets",
            Some("priority"),
            "TEXT",
            "Urgency of the ticket: low, normal or high",
        ),
        (
            "tickets",
            Some("updated_at"),
            "TEXT",
            "When the ticket was last changed",
        ),
    ]
}

fn json_string(value: &str) -> String {
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The documented demo pipeline. Paths are relative to the config file.
pub fn pipeline_config_json(sqlite_file: &str, target_dir: &str) -> String {
    let metadata = METADATA_COLUMNS
        .iter()
        .map(|c| json_string(c))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"{{
  "schema_version": 1,
  "name": "dataset-d-support-tickets",
  "source": {{
    "kind": "relational",
    "connection": {{ "type": "sqlite_file", "path": {sqlite} }},
    "query": {query},
    "max_records": 100000
  }},
  "mapping": {{
    "id_column": "ticket_id",
    "text_columns": ["subject", "body"],
    "metadata_columns": [{metadata}],
    "timestamp_column": "updated_at",
    "approved_secret_columns": [],
    "redact_columns": []
  }},
  "chunking": {{ "strategy": "heading_aware", "max_tokens": 40, "overlap_tokens": 6 }},
  "tokenizer": {{ "kind": "whitespace" }},
  "embedding": {{
    "provider": "fixture",
    "model": "sqlly-fixture-token-hash",
    "revision": "v1",
    "dimensions": 32,
    "batch_size": 16,
    "concurrency": 2,
    "max_input_tokens": 64,
    "cost": {{ "per_million_tokens": 0.0, "currency": "USD" }}
  }},
  "target": {{ "path": {target}, "table": "{TABLE}", "isolation": "test_dataset" }},
  "delete_policy": "propagate",
  "indexes": [{{ "column": "source_id", "name": "support_chunks_source_id", "spec": "b_tree" }}],
  "commit_every_records": 16
}}
"#,
        sqlite = json_string(sqlite_file),
        query = json_string(SOURCE_QUERY),
        target = json_string(target_dir),
    )
}
