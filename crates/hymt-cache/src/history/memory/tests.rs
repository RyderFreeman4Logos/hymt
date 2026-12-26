use super::TranslationSpan;
use crate::HistoryDB;
use std::os::unix::fs::PermissionsExt;

#[test]
fn exact_ranges_require_complete_unambiguous_paragraphs() {
    let dir = tempfile::tempdir().unwrap();
    let db = HistoryDB::new(dir.path().join("history.db"));
    let original = "First\r\n\r\nLast\n\nTail";
    let output = "甲\r\n\r\n乙\n\n丙";
    let spans = [
        TranslationSpan {
            source_bytes: 0..5,
            output_bytes: 0..3,
        },
        TranslationSpan {
            source_bytes: 9..13,
            output_bytes: 7..10,
        },
        TranslationSpan {
            source_bytes: 15..19,
            output_bytes: 12..15,
        },
    ];
    db.remember_translation(original, output, "en", "zh", &spans, false)
        .unwrap();
    let find = |text| db.restore_translation(text, "zh", "en").unwrap();
    assert_eq!(find(output).as_deref(), Some(original));
    assert_eq!(find("甲\r\n\r\n乙").as_deref(), Some("First\r\n\r\nLast"));
    assert_eq!(find("乙\n\n丙").as_deref(), Some("Last\n\nTail"));
    assert_eq!(find("甲").as_deref(), Some("First"));
    for edited in ["甲\n\n乙", "甲\r", "乙\n", " 甲", "甲\r\n\r\n丙", ""] {
        assert_eq!(find(edited), None);
    }
    assert_eq!(db.restore_translation(output, "en", "zh").unwrap(), None);
    assert_eq!(db.restore_translation(output, "ja", "en").unwrap(), None);
    assert_eq!(db.restore_translation("甲", "ja", "en").unwrap(), None);
    db.remember_translation("Another", "甲", "en", "zh", &[], false)
        .unwrap();
    assert_eq!(find("甲"), None);
    assert_eq!(find(output).as_deref(), Some(original));
}

#[test]
fn private_memory_is_opt_in_deduplicated_and_cleared_with_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.db");
    let db = HistoryDB::new(&path);
    let owner = HistoryDB::new(&path).with_memory_scope("bot1:42");
    let unknown = HistoryDB::new(&path).with_memory_scope("");
    assert_eq!(db.restore_translation("译文", "zh", "en").unwrap(), None);
    unknown
        .remember_translation("Secret", "译文", "en", "zh", &[], false)
        .unwrap();
    assert!(!path.exists());

    std::fs::write(&path, "").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(db.restore_translation("译文", "zh", "en").unwrap(), None);
    for _ in 0..2 {
        owner
            .remember_translation("Secret", "译文", "en", "zh", &[], false)
            .unwrap();
    }
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(
        owner
            .restore_translation("译文", "zh", "en")
            .unwrap()
            .as_deref(),
        Some("Secret")
    );
    for other in [
        &db,
        &unknown,
        &HistoryDB::new(&path).with_memory_scope("bot2:42"),
    ] {
        assert_eq!(other.restore_translation("译文", "zh", "en").unwrap(), None);
    }
    db.remember_translation("Local", "译文", "en", "zh", &[], false)
        .unwrap();
    assert_eq!(
        db.restore_translation("译文", "zh", "en")
            .unwrap()
            .as_deref(),
        Some("Local")
    );
    let conn = rusqlite::Connection::open(&path).unwrap();
    let counts: (i64, i64) = conn
        .query_row(
            "SELECT (SELECT count(*) FROM memory_texts), (SELECT count(*) FROM memory_pairs)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(counts, (3, 2));
    assert_eq!(db.clear().unwrap(), 0);
    assert_eq!(owner.restore_translation("译文", "zh", "en").unwrap(), None);
    assert_eq!(db.restore_translation("译文", "zh", "en").unwrap(), None);
}

#[test]
fn only_observed_stdout_framing_creates_an_alias_and_conflicts_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let db = HistoryDB::new(dir.path().join("history.db"));
    assert!(!db.stdout_framing());
    let db = db.with_stdout_framing(true);
    assert!(db.stdout_framing());
    let find = |text| db.restore_translation(text, "zh", "en").unwrap();
    db.remember_translation("A", "甲", "en", "zh", &[], false)
        .unwrap();
    assert_eq!(find("甲\n"), None);
    db.remember_translation("A", "甲", "en", "zh", &[], true)
        .unwrap();
    assert_eq!(find("甲\n").as_deref(), Some("A"));
    assert_eq!(find("甲\r\n"), None);
    db.remember_translation("B", "甲\n", "en", "zh", &[], true)
        .unwrap();
    assert_eq!(find("甲\n"), None);
    assert_eq!(find("甲\n\n"), None);
    db.remember_translation("B", "甲", "en", "zh", &[], false)
        .unwrap();
    assert_eq!(find("甲"), None);
}

#[test]
fn same_prefix_requires_exact_bytes_and_differing_gaps_break_a_run() {
    let dir = tempfile::tempdir().unwrap();
    let db = HistoryDB::new(dir.path().join("history.db"));
    let spans = [
        TranslationSpan {
            source_bytes: 1..2,
            output_bytes: 1..18,
        },
        TranslationSpan {
            source_bytes: 3..4,
            output_bytes: 19..20,
        },
    ];
    db.remember_translation("<A+B>", "<0123456789abcdefX-B>", "en", "zh", &spans, false)
        .unwrap();
    let find = |text| db.restore_translation(text, "zh", "en").unwrap();
    assert_eq!(find("0123456789abcdefX").as_deref(), Some("A"));
    assert_eq!(find("0123456789abcdefY"), None);
    assert_eq!(find("0123456789abcdefX-B"), None);
    db.remember_translation("<A-B>", "<0123456789abcdefX-B>", "en", "zh", &spans, false)
        .unwrap();
    assert_eq!(find("0123456789abcdefX-B").as_deref(), Some("A-B"));
    assert_eq!(find("<0123456789abcdefX-B>"), None);
}

#[test]
fn repeated_occurrences_are_resolved_by_complete_range_and_corruption_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let db = HistoryDB::new(dir.path().join("history.db"));
    let spans: Vec<_> = [0, 3, 6]
        .into_iter()
        .map(|i| TranslationSpan {
            source_bytes: i..i + 1,
            output_bytes: i..i + 1,
        })
        .collect();
    let text = "x\n\nx\n\ny";
    db.remember_translation("A\n\nB\n\nC", text, "en", "zh", &spans, false)
        .unwrap();
    let find = |query| db.restore_translation(query, "zh", "en").unwrap();
    assert_eq!(find("x"), None);
    assert_eq!(find("x\n\ny").as_deref(), Some("B\n\nC"));
    assert_eq!(find("x\n\nx").as_deref(), Some("A\n\nB"));
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    conn.execute("UPDATE memory_spans SET source_end=1000", [])
        .unwrap();
    assert!(db.restore_translation("x", "zh", "en").is_err());
}

#[test]
fn invalid_ranges_do_not_partially_admit_whole_documents() {
    let dir = tempfile::tempdir().unwrap();
    let db = HistoryDB::new(dir.path().join("history.db"));
    db.remember_translation(" ", "甲", "en", "zh", &[], false)
        .unwrap();
    db.remember_translation("A", "\n", "en", "zh", &[], false)
        .unwrap();
    db.remember_translation("A", "甲", "en", "en", &[], false)
        .unwrap();
    assert!(!db.path().exists());
    for range in [0..1, 0..10, 3..3] {
        let invalid = TranslationSpan {
            source_bytes: 0..1,
            output_bytes: range,
        };
        assert!(db
            .remember_translation("A", "甲", "en", "zh", &[invalid], false)
            .is_err());
    }
    assert_eq!(db.restore_translation("甲", "zh", "en").unwrap(), None);
}

#[test]
fn adjacent_paragraphs_keep_original_separators_only_for_exact_output() {
    let dir = tempfile::tempdir().unwrap();
    let db = HistoryDB::new(dir.path().join("history.db"));
    let spans = [
        TranslationSpan {
            source_bytes: 1..2,
            output_bytes: 1..4,
        },
        TranslationSpan {
            source_bytes: 6..7,
            output_bytes: 6..9,
        },
    ];
    db.remember_translation("<A\r\n\r\nB>", "<甲\n\n乙>", "en", "zh", &spans, false)
        .unwrap();
    let find = |text| db.restore_translation(text, "zh", "en").unwrap();
    assert_eq!(find("甲\n\n乙").as_deref(), Some("A\r\n\r\nB"));
    assert_eq!(find("甲\r\n\r\n乙"), None);
}

#[test]
fn existing_wal_and_shm_are_private_before_memory_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db = HistoryDB::new(dir.path().join("history.db"));
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE prior(id INTEGER);")
        .unwrap();
    let paths = ["history.db", "history.db-wal", "history.db-shm"].map(|f| dir.path().join(f));
    for path in &paths {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    db.remember_translation("Private", "译文", "en", "zh", &[], false)
        .unwrap();
    for path in &paths {
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
}
