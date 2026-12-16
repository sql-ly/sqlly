use std::io::{BufReader, Cursor, Read};

use sqlly_retrieval::{
    JudgmentSource, QrelsFormat, QrelsImportOptions, QueryId, RecordId, import_qrels,
    import_qrels_csv, import_qrels_jsonl, import_qrels_reader, import_qrels_trec,
};

#[test]
fn trec_qrels_parse_graded_relevance_and_skip_comments() {
    let input = "# TREC qrels\r\n\r\nq1 0 doc-a 2\r\nq1\t0\tdoc-b\t0\r\n  q2 Q0 doc-c +1  \r\n";
    let imported = import_qrels_trec(input, &QrelsImportOptions::imported()).unwrap();
    assert_eq!(imported.record_count(), 3);
    let q1 = &imported.judgments()[&QueryId::from("q1")];
    assert_eq!(q1[&RecordId::from("doc-a")].grade, 2);
    assert_eq!(q1[&RecordId::from("doc-b")].grade, 0);
    let q2 = &imported.judgments()[&QueryId::from("q2")];
    assert_eq!(q2[&RecordId::from("doc-c")].grade, 1);
    assert!(
        q1.values()
            .all(|judgment| judgment.source == JudgmentSource::Imported)
    );
    // Same judgments in every format produce the same fingerprint.
    let jsonl = "{\"query_id\":\"q1\",\"record_id\":\"doc-a\",\"grade\":2}\n{\"query_id\":\"q1\",\"record_id\":\"doc-b\",\"grade\":0}\n{\"query_id\":\"q2\",\"record_id\":\"doc-c\",\"grade\":1}\n";
    let csv = "query_id,record_id,grade\nq1,doc-a,2\nq1,doc-b,0\nq2,doc-c,1\n";
    let options = QrelsImportOptions::imported();
    assert_eq!(
        import_qrels_jsonl(jsonl, &options).unwrap().fingerprint(),
        imported.fingerprint()
    );
    assert_eq!(
        import_qrels_csv(csv, &options).unwrap().fingerprint(),
        imported.fingerprint()
    );
    assert_eq!(
        import_qrels(input, QrelsFormat::Trec, &options).unwrap(),
        imported
    );
}

#[test]
fn trec_qrels_refuse_negative_duplicate_and_malformed_lines() {
    let options = QrelsImportOptions::imported();
    let negative = import_qrels_trec("q1 0 doc-a -1\n", &options).unwrap_err();
    assert!(negative.to_string().contains("line 1"));
    assert!(negative.to_string().contains("negative TREC grade"));
    let duplicate = import_qrels_trec("q1 0 doc-a 1\nq1 0 doc-a 2\n", &options).unwrap_err();
    assert!(duplicate.to_string().contains("duplicate qrels judgment"));
    for bad in [
        "q1 0 doc-a\n",
        "q1 0 doc-a 1 extra\n",
        "q1 0 doc-a one\n",
        "q1 0 doc-a 1.5\n",
        "q1 0 doc-a 99999999999\n",
        "# only a comment\n\n",
        "",
        "q1 0 doc-a 1\rq2 0 doc-b 1",
    ] {
        assert!(
            import_qrels_trec(bad, &options).is_err(),
            "accepted {bad:?}"
        );
    }
    let error = import_qrels_trec("q1 0 doc-a 1\nq1 0 doc-b x\n", &options).unwrap_err();
    assert!(error.to_string().contains("line 2"));
}

#[test]
fn qrels_format_names_parse() {
    assert_eq!(QrelsFormat::parse("JSONL"), Some(QrelsFormat::JsonLines));
    assert_eq!(QrelsFormat::parse("csv"), Some(QrelsFormat::Csv));
    assert_eq!(QrelsFormat::parse("trec"), Some(QrelsFormat::Trec));
    assert_eq!(QrelsFormat::parse("xml"), None);
    for format in [QrelsFormat::JsonLines, QrelsFormat::Csv, QrelsFormat::Trec] {
        assert_eq!(QrelsFormat::parse(format.as_str()), Some(format));
    }
}

#[test]
fn streaming_qrels_reader_handles_bom_all_formats_and_byte_limits() {
    let options = QrelsImportOptions::imported();
    let jsonl = "\u{feff}{\"query_id\":\"q1\",\"record_id\":\"doc-a\",\"grade\":2}\n";
    let csv = "\u{feff}query_id,record_id,grade\nq1,doc-a,2\n";
    let trec = "\u{feff}q1 0 doc-a 2\n";

    let from_jsonl = import_qrels_jsonl(jsonl, &options).unwrap();
    let from_jsonl_reader = import_qrels_reader(
        Cursor::new(jsonl.as_bytes()),
        QrelsFormat::JsonLines,
        &options,
    )
    .unwrap();
    let from_csv_reader =
        import_qrels_reader(Cursor::new(csv.as_bytes()), QrelsFormat::Csv, &options).unwrap();
    let from_trec_reader =
        import_qrels_reader(Cursor::new(trec.as_bytes()), QrelsFormat::Trec, &options).unwrap();
    assert_eq!(from_jsonl, from_jsonl_reader);
    assert_eq!(from_jsonl.fingerprint(), from_csv_reader.fingerprint());
    assert_eq!(from_jsonl.fingerprint(), from_trec_reader.fingerprint());

    struct InfiniteReader(usize);
    impl Read for InfiniteReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            buf.fill(b'a');
            self.0 += buf.len();
            Ok(buf.len())
        }
    }
    let mut tight = QrelsImportOptions::imported();
    tight.limits.max_bytes = 64;
    for format in [QrelsFormat::JsonLines, QrelsFormat::Trec, QrelsFormat::Csv] {
        let mut reader = BufReader::with_capacity(32, InfiniteReader(0));
        let error = import_qrels_reader(&mut reader, format, &tight).unwrap_err();
        assert!(
            error.to_string().contains("byte limit"),
            "{format:?}: {error}"
        );
        assert!(
            reader.get_ref().0 <= 128,
            "{format:?}: reader should stop at max_bytes, read {} bytes",
            reader.get_ref().0
        );
    }

    // CSV max_records enforced during parsing.
    let mut one_row = QrelsImportOptions::imported();
    one_row.limits.max_records = 1;
    let two_rows = "query_id,record_id,grade\nq1,a,1\nq1,b,1\n";
    assert!(import_qrels_csv(two_rows, &one_row).is_err());
}
