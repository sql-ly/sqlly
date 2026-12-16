# SQLLY Lance Studio synthetic demo

This generator creates a local Acme support knowledge base with 5,120 chunks, 1,280 documents, 60 judged queries, and a deliberate E-417 retrieval failure. All records and vectors are synthetic; the hand-constructed vectors exercise retrieval behavior and are not evidence of embedding-model quality.

## Generate

From `client/`, run `cargo run -p sqlly-lance --example generate-studio-demo -- --output /tmp/sqlly-lance-studio`. The command refuses an existing output directory unless you pass `--overwrite`, and overwrite is accepted only when that directory contains this generator's `manifest.json`.

Open `/tmp/sqlly-lance-studio/chunks.lance` as a raw Lance dataset or `/tmp/sqlly-lance-studio` as an embedded LanceDB database. The output also contains `manifest.json`, `judgments.json`, `search-lab-judgments.jsonl`, `search-lab-judgments-approximate-miss.jsonl`, `traces/context-budget-drop.jsonl`, and a `documents` table.

The `chunks` table has a native full-text (BM25) index on `text`, built before the good release, so full-text and hybrid search work on both releases. The manifest names the column in `full_text_index_column`.

It also has an IVF_PQ vector index on `vector` (`vector_ivf_pq`: L2, 16 partitions, one 8-dimension sub-vector), built before the good release, so approximate search and an Approximate Search Lab lane work. The index is deliberately coarse: many chunks share a PQ code, so approximate search keeps the judged chunk first for only about half of the judged queries, where exact search keeps all of them first. The generator measures this at the good release and records it in the manifest's `vector_index` block (`approximate_rank_one` against `exact_rank_one`).

## Judgment files

`judgments.json` is the generator's own record of the 60 judged queries: a JSON array with each query vector, its relevant chunk, and the measured ranks. It documents the scenario; Search Lab does not import it, and its `query-000`-style IDs do not exist in a Search Lab suite.

`search-lab-judgments.jsonl` is for Search Lab. It is JSON Lines qrels (`query_id`, `record_id`, `grade`) for the query ID `lance.current_search`, which is the suite query Search Lab builds from the search last run on the Search tab. To use it, run the printed E-417 vector on the Search tab, open Search Lab, choose the JSONL import format, and import the file. It grades `chunk-00042` 2 (the answer) and the four near-duplicate distractors `chunk-00043` to `chunk-00046` 0, so Hit@K, MRR and nDCG become available after the experiment runs. The grades only describe the E-417 search; imported against any other current search they still load, but say nothing about its results.

`search-lab-judgments-approximate-miss.jsonl` shows the approximate lane losing quality, which the E-417 search does not (approximate search finds `chunk-00042` first too). The generator picks the judged query that approximate search ranks worst at the bad release (missing from its top 5 when possible, while exact search ranks it first) and grades only that query's chunk 2. The manifest's `vector_index.approximate_miss` block and the generator output name the query, its vector, filter, version and both measured ranks. Run that vector with that filter on the Search tab, import the file in Search Lab, and run an exact baseline against an approximate candidate: MRR and nDCG then differ between the lanes, and Hit@K does too while the chunk stays outside the approximate top K.

## E-417 walkthrough

The good release keeps `chunk-00042` in region `US`; the broken release moves that same stable chunk to region `CA`. Search its printed query vector with `region = 'US'` and top K 5 on each version, then change only the filter to `region IN ('US', 'CA')` on the broken version.

The generator executes exact searches before writing the manifest. It requires the E-417 chunk to be rank 1 in the good release, absent in the broken release with the original filter, and rank 1 again with the candidate filter; every other judged query must be rank 1 in both good configurations. The actual dataset version numbers and ranks are recorded in `manifest.json`, not assumed to be fixed values.

The region predicate is a synthetic relevance constraint, not an authorization or tenant boundary. Do not use this example as advice to weaken a production access-control filter.

## RAG traces

The output's `traces/context-budget-drop.jsonl` is the checked-in fixture `client/fixtures/lance-studio/traces/context-budget-drop.jsonl` with its dataset versions set to the releases this run created: the empty-retrieval trace points at the bad release and the others at the good release, and both E-417 traces gain `query.vector` (the E-417 query vector) so Open in Detective needs nothing pasted. The manifest names the file in `rag_trace_file`. The checked-in copy uses versions 22 and 23, the versions the current generator produces.

## References and reset

`good-release` and `bad-release` are tags on the good and bad versions of the `chunks` table, so the explorer and Time Machine show both releases without a setup step, and the manifest records which versions they name. They are retained versions of the same table, so version comparison does not change the table head. The candidate is a search configuration on the bad release, not a claim that a data repair has already been applied.

To reset, rerun the generator with the same output path and `--overwrite`. Use only a disposable generated directory; the command removes its generated table directories and reports before recreating them.
