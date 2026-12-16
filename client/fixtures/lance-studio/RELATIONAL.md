# Dataset D: relational-to-vector demo

Dataset D is a small synthetic support database (24 customers, 6 products and 120 tickets by default) for rehearsing "from SQL to a searchable AI dataset" offline. It contains no real customer data; the `api_token` and `password_hash` columns hold fake placeholders that exist only to prove secret-looking columns stay out of the Lance table unless you approve them.

## Generate

From `client/`, run `cargo run --locked -p sqlly-lance --example generate-relational-demo -- --output target/demo-fixtures/relational`. Use `--tickets 12..=100000` to change the size. The output directory gets `support.sqlite`, `update.sql`, `pipeline.json`, `column-descriptions.json` and `manifest.json`; nothing large is checked into git.

The SQL is SQLite. The same three tables are easy to recreate on SQL Server or PostgreSQL, but the generated statements are not claimed to run there unchanged.

## Ingest, rerun and update

1. Dry run: `sqlly-cli ingest --config target/demo-fixtures/relational/pipeline.json` reads the source read-only and prints what would change.
2. Write the isolated test table: add `--write`. The pipeline creates `lance/support_chunks__test` with one or more heading-aware chunks per ticket, offline fixture vectors and full lineage.
3. Run step 2 again: the report says `no_op` and nothing is written.
4. Apply the source change with `sqlite3 target/demo-fixtures/relational/support.sqlite < target/demo-fixtures/relational/update.sql`, then run step 2 again. Exactly `TCK-00003` and `TCK-00007` are reprocessed, `TCK-00011` is deleted (the demo pipeline uses `delete_policy = propagate`), and the customer email change is ignored because email is not an ingested field.

`manifest.json` lists the allowed fields, the secret columns, every expected source id and the expected after-update sets. Chunk counts are measured by each run report rather than predicted in the manifest.

## Join and metadata search

The acceptance test `cargo test -p sqlly-services --test lance_ingestion` runs the whole flow, searches the chunks, joins the hits with the current ticket status, priority, customer name and tier from the same SQLite file, searches `column-descriptions.json` by meaning, and checks that the source file is byte-for-byte unchanged by every ingestion step.

## Reset

Rerun the generator with the same `--output` and `--overwrite`. Overwrite requires this generator's `manifest.json` marker and removes only the files it created plus the `lance` directory.
