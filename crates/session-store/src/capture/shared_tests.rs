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

#[test]
fn native_public_system_and_attachment_roundtrips_preserve_identity_and_raw_fields() {
    let mut public = history_entry("public", "PRIVATE_MODEL_BODY".into());
    public.item = Item::system_message("PRIVATE_MODEL_BODY");
    public.annotation.input_metadata = Some(
        crate::HistoryInputMetadata::new(
            crate::HistoryInputUsePolicy {
                recording_material: crate::InputEvidenceUse::Include,
                memory_evidence: crate::InputEvidenceUse::Include,
                observation: crate::InputObservationUse::Readable,
                compaction: crate::InputCompactionUse::Retain,
            },
            None,
            Some(crate::PublicSystemItem {
                kind: "notice".into(),
                body: "PUBLIC_BODY".into(),
                presentation: crate::PublicSystemPresentation::Context,
            }),
        )
        .unwrap(),
    );
    let mut tool = history_entry("tool", String::new());
    tool.item = Item::tool_result_item_with_attachments(
        "call",
        "summary",
        Some("content".into()),
        false,
        vec![agen::tool::Attachment::Image(
            agen::tool::ImageAttachment::new("image/png", vec![1, 2, 3]),
        )],
    );
    let native = SessionCapture::from_complete_history("s", "seg", vec![public, tool]).unwrap();
    let portable = SessionCapture::decode(
        &native.encode(CaptureLimits::default()).unwrap(),
        CaptureLimits::default(),
    )
    .unwrap();
    assert_eq!(native.capture_id(), portable.capture_id());
    for capture in [&native, &portable] {
        let reference = capture
            .scoped_ref(&SessionEntryRef::parse("Epublic").unwrap())
            .unwrap();
        assert_eq!(
            capture
                .read_raw(
                    &reference,
                    CapturePurpose::Observation,
                    RawField::PublicSystem,
                    0,
                    100
                )
                .unwrap()
                .text,
            "PUBLIC_BODY"
        );
        let page = capture
            .slice(CapturePurpose::Observation, None, 10, 8192)
            .unwrap();
        assert_eq!(page.slice().items[0].field, RawField::PublicSystem);
        assert!(matches!(
            page.slice().items[0].metadata,
            CaptureBodyMetadata::PublicSystem
        ));
        assert!(page.slice().items.iter().any(|item| matches!(
            item.metadata,
            CaptureBodyMetadata::ToolResult {
                attachment_count: 1,
                ..
            }
        )));
        assert!(
            capture
                .read(ReadSelector::Id("Etool"), ReadOptions::default())
                .entries[0]
                .text
                .contains("attachments: 1")
        );
    }
    let mut changed = portable.entries().cloned().collect::<Vec<_>>();
    let CaptureBody::ToolResult {
        attachment_count, ..
    } = &mut changed[1].body
    else {
        panic!("tool")
    };
    *attachment_count = 2;
    let changed =
        SessionCapture::from_entries("s", "seg", 2, changed, CaptureLimits::default()).unwrap();
    assert_ne!(portable.capture_id(), changed.capture_id());
}

#[test]
fn partial_canonical_identity_binds_offset_descriptor_and_boundary() {
    use crate::public_material::*;
    let segment = crate::SegmentId::now_v7();
    let descriptor = PublicMaterialDescriptor {
        identity: PublicMaterialIdentity {
            segment_id: segment,
            entry_ref: "Eboundary".into(),
        },
        canonical_order: 0,
        origin: PublicMaterialOrigin::HostRunBoundary,
        sha256: "a".repeat(64),
        total_bytes: 100,
    };
    let entry = CaptureEntryDto {
        entry_id: "boundary".into(),
        order: 0,
        source: CaptureSource {
            segment_id: segment.to_string(),
            entry_index: 0,
            provenance: SessionEntryProvenance::LegacyUnknown,
            history_origin: None,
            derived_from: vec![],
        },
        policy: CaptureUsePolicy {
            recording_material: true,
            memory_evidence: false,
            observation_readable: false,
        },
        body: CaptureBody::CanonicalPublic {
            descriptor,
            byte_offset: 2,
            text: "fragment".into(),
            boundary: Some(PublicRunBoundary::Yielded),
        },
    };
    let capture = |entry| {
        SessionCapture::from_entries("s", "view", 1, vec![entry], CaptureLimits::default()).unwrap()
    };
    let original = capture(entry.clone());
    let reference = original
        .scoped_ref(&SessionEntryRef::parse("Eboundary").unwrap())
        .unwrap();
    assert_eq!(
        original
            .read_raw(
                &reference,
                CapturePurpose::Recording,
                RawField::CanonicalPublic,
                0,
                100
            )
            .unwrap()
            .text,
        "fragment"
    );
    let page = original
        .slice(CapturePurpose::Recording, None, 1, 4096)
        .unwrap();
    assert_eq!(page.slice().items[0].field, RawField::CanonicalPublic);
    assert!(matches!(
        page.slice().items[0].metadata,
        CaptureBodyMetadata::CanonicalPublic { byte_offset: 2, .. }
    ));
    for axis in 0..3 {
        let mut changed = entry.clone();
        let CaptureBody::CanonicalPublic {
            descriptor,
            byte_offset,
            boundary,
            ..
        } = &mut changed.body
        else {
            unreachable!()
        };
        match axis {
            0 => *byte_offset = 3,
            1 => descriptor.total_bytes = 101,
            _ => *boundary = Some(PublicRunBoundary::Resumed),
        };
        let changed = capture(changed);
        assert_ne!(changed.capture_id(), original.capture_id());
        assert!(matches!(
            changed.read_raw(
                &reference,
                CapturePurpose::Recording,
                RawField::CanonicalPublic,
                0,
                100
            ),
            Err(CaptureError::ForeignReference)
        ));
    }
    let roundtrip = SessionCapture::decode(
        &original.encode(CaptureLimits::default()).unwrap(),
        CaptureLimits::default(),
    )
    .unwrap();
    assert_eq!(original.capture_id(), roundtrip.capture_id());
}

#[test]
fn tiny_empty_and_id_selection_retain_native_handles_without_transport_materialization() {
    let history = Arc::new(History::from_entries(vec![
        history_entry("old", "λ".repeat(5 * 1024 * 1024)),
        history_entry("selected", "selected proof".into()),
        history_entry("new", "z".repeat(10 * 1024 * 1024)),
    ]));
    let full = SessionCapture::from_history_view("s", "seg", history.clone()).unwrap();
    let tiny = full.select_order_range(1..2).unwrap();
    let empty = full.select_order_range(2..2).unwrap();
    let retained = full.retain_entries(|id| id == "selected");
    assert!(empty.entries.is_empty());
    for (capture, order) in [(&tiny, 0), (&retained, 1)] {
        assert_eq!(capture.entries.len(), 1);
        let entry = &capture.entries[0];
        assert_eq!(entry.order, order);
        assert_eq!(entry.source_index(), 1);
        assert!(Arc::ptr_eq(&entry.history.as_ref().unwrap().0, &history));
        assert!(entry.dto.get().is_none());
        assert!(
            capture
                .read(ReadSelector::Id("Eselected"), ReadOptions::default())
                .entries[0]
                .text
                .contains("selected proof")
        );
    }
    assert!(full.entries.iter().all(|entry| entry.dto.get().is_none()));
    // Even an earlier explicit export of the selected entry cannot force its
    // obsolete order/body cache into a newly selected native view.
    full.entries[1].dto();
    let selected_again = full.select_order_range(1..2).unwrap();
    assert!(selected_again.entries[0].dto.get().is_none());
    assert_eq!(selected_again.entries().next().unwrap().order, 0);
}

#[test]
fn serde_export_honors_explicit_portable_admission_limits_without_changing_wire() {
    let limits = CaptureLimits {
        max_identity_bytes: 128 * 1024,
        ..Default::default()
    };
    let capture =
        SessionCapture::from_entries("日本語\\\"".repeat(10000), "seg", 0, vec![], limits).unwrap();
    assert!(capture.encode(CaptureLimits::default()).is_err());
    let bytes = serde_json::to_vec(&capture).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value.as_object().unwrap().len(), 5);
    let restored = SessionCapture::decode(&bytes, limits).unwrap();
    assert_eq!(capture.capture_id(), restored.capture_id());
    assert!(serde_json::to_vec(&restored).is_ok());
}

#[test]
fn checked_ranges_materialize_only_selected_eligible_native_bodies() {
    let mut recording_only = history_entry("recording", "r".repeat(1024 * 1024));
    recording_only.annotation.input_metadata = Some(
        crate::HistoryInputMetadata::new(
            crate::HistoryInputUsePolicy {
                recording_material: crate::InputEvidenceUse::Include,
                memory_evidence: crate::InputEvidenceUse::Exclude,
                observation: crate::InputObservationUse::Hidden,
                compaction: crate::InputCompactionUse::Retain,
            },
            None,
            None,
        )
        .unwrap(),
    );
    let history = Arc::new(History::from_entries(vec![
        history_entry("old", "λ".repeat(5 * 1024 * 1024)),
        history_entry("middle", "selected proof".into()),
        recording_only,
        history_entry("end", "end proof".into()),
        history_entry("new", "z".repeat(10 * 1024 * 1024)),
    ]));
    let capture = SessionCapture::from_history_view("s", "seg", history).unwrap();
    let middle = capture
        .scoped_ref(&SessionEntryRef::parse("Emiddle").unwrap())
        .unwrap();
    let selected = capture
        .checked_range(&middle, &middle, CapturePurpose::Observation)
        .unwrap();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].entry_id, "middle");
    assert!(capture.entries[0].dto.get().is_none());
    assert!(capture.entries[1].dto.get().is_some());
    assert!(capture.entries[2].dto.get().is_none());
    let end = capture
        .scoped_ref(&SessionEntryRef::parse("Eend").unwrap())
        .unwrap();
    let range = capture
        .checked_range(&middle, &end, CapturePurpose::Observation)
        .unwrap();
    assert_eq!(
        range
            .iter()
            .map(|entry| entry.entry_id.as_str())
            .collect::<Vec<_>>(),
        ["middle", "end"]
    );
    for index in [0, 2, 4] {
        assert!(capture.entries[index].dto.get().is_none());
    }
}

#[test]
fn native_selection_preserves_explicit_nondefault_read_admission_limits() {
    let count = CaptureReadLimits::default().max_entries + 1;
    let history = Arc::new(History::from_entries(
        (0..count)
            .map(|index| history_entry(&format!("entry{index}"), "proof".into()))
            .collect(),
    ));
    assert!(matches!(
        SessionCapture::from_history_view("s", "seg", history.clone()),
        Err(CaptureError::ResourceLimit {
            dimension: "entries",
            ..
        })
    ));
    let limits = CaptureReadLimits {
        max_entries: count,
        ..Default::default()
    };
    let capture =
        SessionCapture::from_history_view_with_limits("s", "seg", history, limits).unwrap();
    let retained = capture.retain_entries(|_| true);
    let selected = capture.select_order_range(0..count as u64).unwrap();
    for view in [&retained, &selected] {
        assert_eq!(view.entries.len(), count);
        assert_eq!(view.capture_id(), capture.capture_id());
        assert!(view.entries.iter().all(|entry| entry.dto.get().is_none()));
    }
}

#[test]
fn native_serde_export_charges_escaped_bodies_metadata_and_the_complete_envelope() {
    for text in ["", "λ🙂", "\0\"\\\n"] {
        let mut capture = SessionCapture::from_history_view(
            "s\"\\λ",
            "seg\"\\λ",
            Arc::new(History::from_entries(vec![history_entry(
                "proof",
                text.into(),
            )])),
        )
        .unwrap();
        let expected = capture.encode(CaptureLimits::default()).unwrap();
        for (limit, allowed) in [
            (expected.len() - 1, false),
            (expected.len(), true),
            (expected.len() + 1, true),
        ] {
            capture.export_limits.max_bytes = limit;
            let result = serde_json::to_vec(&capture);
            if allowed {
                assert_eq!(result.unwrap(), expected);
            } else {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("dimension=encoded_bytes"), "{error}");
                assert!(error.contains(&format!("limit={limit}")), "{error}");
            }
        }
    }
    let capture = SessionCapture::from_history_view(
        "s",
        "seg",
        Arc::new(History::from_entries(vec![history_entry(
            "large",
            format!("ESCAPED_BODY{}", "\0".repeat(4 * 1024 * 1024)),
        )])),
    )
    .unwrap();
    let error = serde_json::to_vec(&capture).unwrap_err().to_string();
    assert!(error.contains("dimension=encoded_bytes"), "{error}");
    assert!(!error.contains("ESCAPED_BODY"));
    assert!(matches!(
        capture.encode(CaptureLimits::default()),
        Err(CaptureError::ResourceLimit {
            dimension: "encoded_bytes",
            ..
        })
    ));
    assert!(
        capture
            .read(
                ReadSelector::Id("Elarge"),
                ReadOptions {
                    max_bytes: 128,
                    ..Default::default()
                }
            )
            .entries[0]
            .text
            .len()
            <= 128
    );
}
