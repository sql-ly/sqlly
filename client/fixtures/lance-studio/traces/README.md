# Synthetic RAG traces

Hand-written traces in the `sqlly.rag_trace` v1 format (see `docs/lance-rag-trace-schema.md`) for the RAG trace inspector tests. The IDs echo the Acme support demo, but no application produced these traces and the scores are illustrative values, not measurements.

The dataset versions match the studio demo (`generate-studio-demo`): 22 is its good release and 23 its bad release. The generator also writes a copy into its output with the versions it actually created, recorded in the manifest's `rag_trace_file`.

- `acme-e417-budget-drop`: retrieval returns the answer chunk `chunk-00042` at rank 2, and the 400-token context budget drops it, so it is never sent to the model. The answer cites one chunk that was not in the context and one citation with no chunk ID.
- `acme-e417-empty-retrieval`: a redacted query whose retrieval stage ran and returned nothing (an empty list) while the context stage is `null` (not traced).
- `acme-duplicated-context`: the same chunk twice in the context, a second chunk with identical content, and a traced answer with no citations.
