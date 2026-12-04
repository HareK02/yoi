//! Borrowed/common-history component tests. No provider or Flow implementation is substituted.
use super::*;
use agen::{History, HistoryEntry};

fn history_entry(id: &str, text: String) -> HistoryEntry<SessionHistoryMetadata> {
    HistoryEntry::new(
        Item::user_message(text),
        SessionHistoryMetadata {
            entry_id: crate::LoggedSessionHistoryEntryId(id.into()),
            origin: HistoryOrigin::LocalHumanInput,
            input_metadata: None,
            derivation: None,
        },
    )
}

#[test]
fn long_shared_history_read_search_page_never_materializes_transport_bodies() {
    let history = Arc::new(History::from_entries(vec![
        history_entry("old", format!("OLD_PROOF {}", "λ".repeat(3 * 1024 * 1024))),
        history_entry("middle", "x".repeat(6 * 1024 * 1024)),
        history_entry("new", format!("{} NEW_PROOF", "z".repeat(6 * 1024 * 1024))),
    ]));
    let capture = SessionCapture::from_history_view("s", "seg", history.clone()).unwrap();
    assert!(
        capture
            .entries
            .iter()
            .all(|entry| entry.dto.get().is_none())
    );
    assert!(
        capture
            .entries
            .iter()
            .all(|entry| Arc::ptr_eq(&entry.history.as_ref().unwrap().0, &history))
    );
    for (query, id) in [("OLD_PROOF", "Eold"), ("NEW_PROOF", "Enew")] {
        assert_eq!(
            capture
                .search_checked(&SearchOptions {
                    query: query.into(),
                    ..Default::default()
                })
                .unwrap()[0]
                .id
                .as_str(),
            id
        );
        let read = capture
            .read_checked(
                ReadSelector::Id(id),
                ReadOptions {
                    max_bytes: 128,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(read.truncated);
        assert!(read.entries[0].text.len() <= 128);
        let reference = capture
            .scoped_ref(&SessionEntryRef::parse(id).unwrap())
            .unwrap();
        let raw = capture
            .read_raw(
                &reference,
                CapturePurpose::Observation,
                RawField::MessagePart(0),
                0,
                128,
            )
            .unwrap();
        assert!(raw.next_offset.is_some());
        assert!(raw.text.len() <= 128);
    }
    let page = capture
        .slice(CapturePurpose::Observation, None, 2, 2048)
        .unwrap();
    assert!(page.encoded_len() <= 2048);
    assert!(page.slice().next_cursor.is_some());
    assert!(
        capture
            .entries
            .iter()
            .all(|entry| entry.dto.get().is_none())
    );
    assert!(matches!(
        capture.encode(CaptureLimits::default()),
        Err(CaptureError::ResourceLimit {
            dimension: "encoded_bytes",
            ..
        })
    ));
    assert!(
        capture
            .entries
            .iter()
            .all(|entry| entry.dto.get().is_none())
    );
}

#[test]
fn immutable_view_survives_writer_cow_append_and_version_change() {
    let mut history = Arc::new(History::from_entries(vec![history_entry(
        "proof",
        "old evidence".into(),
    )]));
    let capture = SessionCapture::from_history_view("s", "seg", history.clone()).unwrap();
    let prior_id = capture.capture_id().to_owned();
    let writer = Arc::make_mut(&mut history);
    writer.entries_mut()[0].item = Item::user_message("corrected evidence");
    writer.push_entry(history_entry("late", "late evidence".into()));
    let fresh = SessionCapture::from_history_view("s", "seg", history).unwrap();
    assert_ne!(fresh.capture_id(), prior_id);
    assert_eq!(
        capture
            .search(&SearchOptions {
                query: "old evidence".into(),
                ..Default::default()
            })
            .len(),
        1
    );
    assert!(
        capture
            .search(&SearchOptions {
                query: "late evidence".into(),
                ..Default::default()
            })
            .is_empty()
    );
    assert_eq!(
        fresh
            .search(&SearchOptions {
                query: "corrected evidence".into(),
                ..Default::default()
            })
            .len(),
        1
    );
    assert!(matches!(
        fresh.resolve_ref(
            &capture
                .scoped_ref(&SessionEntryRef::parse("Eproof").unwrap())
                .unwrap(),
            CapturePurpose::Observation
        ),
        Err(CaptureError::ForeignReference)
    ));
}

#[test]
fn scan_metadata_entry_and_query_refusals_are_structured_without_bodies() {
    let history = Arc::new(History::from_entries(vec![history_entry(
        "proof",
        "SECRET🙂".into(),
    )]));
    for (limits, dimension, limit) in [
        (
            CaptureReadLimits {
                max_entries: 0,
                ..Default::default()
            },
            "entries",
            0,
        ),
        (
            CaptureReadLimits {
                max_scan_bytes: 1,
                ..Default::default()
            },
            "scan_bytes",
            1,
        ),
        (
            CaptureReadLimits {
                max_metadata_bytes: 1,
                ..Default::default()
            },
            "metadata_bytes",
            1,
        ),
    ] {
        let error =
            SessionCapture::from_history_view_with_limits("s", "seg", history.clone(), limits)
                .unwrap_err();
        assert!(
            matches!(error,CaptureError::ResourceLimit {phase:"capture",dimension:actual,limit:actual_limit,used,..} if actual==dimension&&actual_limit==limit&&used>limit)
        );
        assert!(!error.to_string().contains("SECRET"));
    }
    let capture = SessionCapture::from_history_view("s", "seg", history).unwrap();
    assert!(matches!(
        capture.search_checked(&SearchOptions {
            query: "x".repeat(64 * 1024 + 1),
            ..Default::default()
        }),
        Err(CaptureError::ResourceLimit {
            phase: "search",
            dimension: "query_bytes",
            limit: 65536,
            used: 65537,
            lower_bound: false
        })
    ));
    let same = Arc::new(History::from_entries(vec![
        history_entry("dup", "one".into()),
        history_entry("dup", "two".into()),
    ]));
    assert!(matches!(
        SessionCapture::from_history_view("s", "seg", same),
        Err(CaptureError::Invalid("conflicting entry identity"))
    ));
}

#[test]
fn adopted_views_reject_hidden_metadata_and_uncommitted_version_collisions() {
    let entry = history_entry("stable", "original".into());
    let mut hidden = entry.clone();
    hidden.annotation.input_metadata = Some(
        crate::HistoryInputMetadata::new(
            crate::HistoryInputUsePolicy {
                recording_material: crate::InputEvidenceUse::Exclude,
                memory_evidence: crate::InputEvidenceUse::Exclude,
                observation: crate::InputObservationUse::Hidden,
                compaction: crate::InputCompactionUse::ReferenceInput,
            },
            None,
            None,
        )
        .unwrap(),
    );
    let views = vec![
        (
            "parent".into(),
            Arc::new(History::from_entries(vec![entry])),
        ),
        (
            "child".into(),
            Arc::new(History::from_entries(vec![hidden])),
        ),
    ];
    assert!(matches!(
        SessionCapture::from_adopted_history_views("s", "child", views, &Default::default()),
        Err(CaptureError::Invalid("adopted entry metadata collision"))
    ));
    let mut original = history_entry("tool", "unused".into());
    original.item = Item::tool_result("call", "original");
    let mut corrected = original.clone();
    corrected.item = Item::tool_result("call", "corrected");
    let parent = Arc::new(History::from_entries(vec![original]));
    let child = Arc::new(History::from_entries(vec![corrected]));
    let views = vec![("parent".into(), parent.clone()), ("child".into(), child)];
    assert!(matches!(
        SessionCapture::from_adopted_history_views(
            "s",
            "child",
            views.clone(),
            &Default::default()
        ),
        Err(CaptureError::Invalid("adopted entry version collision"))
    ));
    let before = SessionCapture::from_history_view("s", "parent", parent).unwrap();
    let after = SessionCapture::from_adopted_history_views(
        "s",
        "child",
        views,
        &std::collections::HashSet::from(["tool".to_string()]),
    )
    .unwrap();
    assert_ne!(before.capture_id(), after.capture_id());
    assert!(
        before
            .read(ReadSelector::Id("Etool"), ReadOptions::default())
            .entries[0]
            .text
            .contains("original")
    );
    assert!(
        after
            .read(ReadSelector::Id("Etool"), ReadOptions::default())
            .entries[0]
            .text
            .contains("corrected")
    );
    assert_eq!(after.evidence_for("Etool").unwrap().segment_id, "parent");
}
