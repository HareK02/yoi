//! Standalone lib tests: real body, policy checks and temporary SQLite, without a
//! model or Session bodies. Only the attribution rows and storage fault are injected.
use super::*;

fn list() -> SubjektivSessionBackendOperation {
    SubjektivSessionBackendOperation::List(SubjektivSessionListRequest {
        session_id: None,
        storage: SubjektivSessionStorageFilter::All,
        cursor: None,
        limit: Some(1),
    })
}

#[test]
fn attribution_faults_correlate_to_individual_calls_without_disclosing_records() {
    let temp = tempfile::tempdir().unwrap();
    let catalog = StandaloneSubjects::open(temp.path().join("state")).unwrap();
    let subject = catalog.create("owner", None).unwrap();
    let id = protocol::WorkerId::now_v7();
    let other = catalog.create("other", None).unwrap();
    let mut connection = catalog.connect(&subject.id, id).unwrap();
    let host = &connection.host;
    let catalog = &host.catalog;
    let context = SubjektivHostContext {
        worker_id: id.to_string(),
        session_id: session_store::SessionId::now_v7().to_string(),
    };
    let read = SubjektivSessionBackendOperation::Read(SubjektivSessionReadRequest {
        session_id: context.session_id.clone(),
        segment_id: "segment".into(),
        entry_ref: "entry".into(),
        mode: SubjektivSessionReadMode::Full,
        cursor: None,
    });
    assert!(matches!(host.session(&context, list()).unwrap(),
        SubjektivSessionBackendResponse::Ok { result: SubjektivSessionBackendResult::List(page) } if page.items.is_empty() && !page.has_more));
    let db = catalog
        .manager
        .scope(&catalog.scope_id)
        .unwrap()
        .open(&catalog.registration)
        .unwrap();
    let mut record = subjektiv::SubjectSessionAttribution::new(
        &subject.id,
        &catalog.scope_id,
        id.to_string(),
        &context.session_id,
    )
    .unwrap();
    record.attributed_at = "private-invalid-date".into();
    let search = SubjektivSessionBackendOperation::Search(SubjektivSessionSearchRequest {
        query: Some("private-query".into()),
        session_id: None,
        kind: None,
        tool_name: None,
        tool_part: SubjektivSessionToolPart::Both,
        cursor: None,
        limit: Some(1),
    });
    let mut seen = std::collections::HashSet::new();
    // Shadow only this connection's attribution table, leaving the immutable store intact.
    for (owner, scope, raw, cause) in [
        (
            &other.id,
            &catalog.scope_id,
            Some(b"private-foreign".to_vec()),
            None,
        ),
        (
            &subject.id,
            &String::from("other-scope"),
            Some(b"private-foreign".to_vec()),
            None,
        ),
        (
            &subject.id,
            &catalog.scope_id,
            Some(b"private-broken-json".to_vec()),
            Some("Decode"),
        ),
        (
            &subject.id,
            &catalog.scope_id,
            Some(serde_json::to_vec(&record).unwrap()),
            Some("Validation"),
        ),
        (
            &subject.id,
            &catalog.scope_id,
            Some(vec![0xff]),
            Some("Decode"),
        ),
        (&subject.id, &catalog.scope_id, None, Some("Storage")),
    ] {
        db.with_connection(|c| {
            if let Some(raw) = raw {
                c.execute_batch("CREATE TEMP TABLE subject_session_attributions AS SELECT * FROM main.subject_session_attributions WHERE 0")?;
                c.execute(
                    "INSERT INTO subject_session_attributions
                     (subject_id, runtime_id, session_id, worker_id, attributed_at, record_json)
                     VALUES (?1, ?2, ?3, ?4, '2026-01-01T00:00:00Z', CAST(?5 AS TEXT))",
                    rusqlite::params![owner, scope, context.session_id, record.worker_id, raw],
                )?;
            } else {
                c.execute_batch("ALTER TABLE subject_session_attributions RENAME TO private_unreadable")?;
            }
            Ok(())
        }).unwrap();
        for (op, stage) in [
            (list(), "Page"),
            (search.clone(), "Page"),
            (read.clone(), "Attribution"),
        ] {
            let mut trace = Vec::new();
            let response = host
                .session_with_diagnostics(&context, op, &mut trace)
                .unwrap();
            let Some(cause) = cause else {
                assert!(trace.is_empty());
                match response {
                    SubjektivSessionBackendResponse::Ok {
                        result: SubjektivSessionBackendResult::List(page),
                    } => assert!(page.items.is_empty() && !page.has_more),
                    SubjektivSessionBackendResponse::Ok {
                        result: SubjektivSessionBackendResult::Search(page),
                    } => assert!(page.items.is_empty() && page.issues.is_empty()),
                    SubjektivSessionBackendResponse::Error { error } if stage == "Attribution" => {
                        assert_eq!(
                            error.code,
                            SubjektivSessionDiagnosticCode::NotFoundOrNotAuthorized
                        )
                    }
                    _ => panic!("foreign row was observable"),
                }
                continue;
            };
            assert!(seen.insert(assert_diagnostic(response, trace, stage, cause)));
        }
        db.with_connection(|c| {
            c.execute_batch("DROP TABLE IF EXISTS temp.subject_session_attributions")?;
            Ok(())
        })
        .unwrap();
    }
    connection.close().unwrap();
}

fn assert_diagnostic(
    response: SubjektivSessionBackendResponse,
    trace: Vec<u8>,
    stage: &str,
    cause: &str,
) -> uuid::Uuid {
    let SubjektivSessionBackendResponse::Error { error } = response else {
        panic!("missing failure")
    };
    assert_eq!(
        error.code,
        SubjektivSessionDiagnosticCode::SubjectUnavailable
    );
    let reference = error
        .message
        .strip_prefix("Bound Subject storage is unavailable. Support reference: ")
        .unwrap();
    let id = uuid::Uuid::parse_str(reference).unwrap();
    assert_eq!(
        String::from_utf8(trace).unwrap(),
        format!("standalone.session.attribution reference={id} stage={stage} cause={cause}\n")
    );
    id
}

// Substitute only current-policy timing. Admission sees the real granted policy;
// supply and subsequent accesses see revocation on the same live connection.
struct RevokeAfterAccess(Mutex<Option<server_api::authorization::CurrentSubjectPolicy>>);
impl subjektiv::CanonicalPermissionSource for RevokeAfterAccess {
    fn subject_permissions(
        &self,
        _: &str,
        _: &str,
    ) -> subjektiv::Result<Option<server_api::authorization::SubjectPermissions>> {
        unreachable!()
    }
    fn current_subject_policy(
        &self,
        _: &str,
        _: &str,
    ) -> subjektiv::Result<Option<server_api::authorization::CurrentSubjectPolicy>> {
        Ok(self.0.lock().unwrap().take())
    }
}

#[test]
fn revocation_at_supply_or_before_access_withholds_failure_and_reference() {
    let temp = tempfile::tempdir().unwrap();
    let mut catalog = StandaloneSubjects::open(temp.path().join("state")).unwrap();
    let subject = catalog.create("owner", None).unwrap();
    let id = protocol::WorkerId::now_v7();
    let granted = catalog
        .store
        .current_subject_policy(&subject.id)
        .unwrap()
        .unwrap();
    let source = Arc::new(RevokeAfterAccess(Mutex::new(Some(granted.clone()))));
    catalog.store = catalog
        .store
        .with_canonical_permission_source(source.clone());
    let mut connection = catalog.connect(&subject.id, id).unwrap();
    let host = &connection.host;
    let context = SubjektivHostContext {
        worker_id: id.to_string(),
        session_id: session_store::SessionId::now_v7().to_string(),
    };
    let catalog = &host.catalog;
    catalog
        .manager
        .scope(&catalog.scope_id)
        .unwrap()
        .open(&catalog.registration)
        .unwrap()
        .with_connection(|c| {
            c.execute_batch(
                "ALTER TABLE subject_session_attributions RENAME TO private_unreadable",
            )?;
            Ok(())
        })
        .unwrap();
    *source.0.lock().unwrap() = Some(granted);
    for _ in 0..2 {
        let mut trace = Vec::new();
        assert!(matches!(
            host.session_with_diagnostics(&context, list(), &mut trace),
            Err(SubjektivHostError::PermissionDenied(_))
        ));
        assert!(trace.is_empty());
    }
    connection.close().unwrap();
}

#[test]
fn deleted_foreign_and_unknown_selectors_stay_indistinguishable_during_storage_failure() {
    let temp = tempfile::tempdir().unwrap();
    let catalog = StandaloneSubjects::open(temp.path().join("state")).unwrap();
    let subject = catalog.create("owner", None).unwrap();
    let id = protocol::WorkerId::now_v7();
    let mut connection = catalog.connect(&subject.id, id).unwrap();
    let host = &connection.host;
    let context = SubjektivHostContext {
        worker_id: id.to_string(),
        session_id: session_store::SessionId::now_v7().to_string(),
    };
    let catalog = &host.catalog;
    let db = catalog
        .manager
        .scope(&catalog.scope_id)
        .unwrap()
        .open(&catalog.registration)
        .unwrap();
    db.with_connection(|c| {
        c.execute_batch("INSERT INTO subject_deletions (subject_id, operation_id, completed, started_at)
            VALUES ('foreign', 'deletion', 1, '2026-01-01T00:00:00Z');
            INSERT INTO subject_deleted_sessions (subject_id, session_id) VALUES ('foreign', 'deleted');")?;
        Ok(())
    }).unwrap();
    for unavailable in [false, true] {
        if unavailable {
            db.with_connection(|c| {
                c.execute_batch(
                    "ALTER TABLE subject_session_attributions RENAME TO private_unreadable",
                )?;
                Ok(())
            })
            .unwrap();
        }
        for selector in ["deleted", "unknown"] {
            let mut trace = Vec::new();
            let op = SubjektivSessionBackendOperation::List(SubjektivSessionListRequest {
                session_id: Some(selector.into()),
                storage: SubjektivSessionStorageFilter::All,
                cursor: None,
                limit: Some(1),
            });
            let response = host
                .session_with_diagnostics(&context, op, &mut trace)
                .unwrap();
            if unavailable {
                assert_diagnostic(response, trace, "Attribution", "Storage");
            } else {
                let SubjektivSessionBackendResponse::Error { error } = response else {
                    panic!("selector was visible")
                };
                assert_eq!(
                    error.code,
                    SubjektivSessionDiagnosticCode::NotFoundOrNotAuthorized
                );
                assert_eq!(
                    error.message,
                    "Session entry was not found or is not authorized"
                );
                assert!(trace.is_empty());
            }
        }
    }
    connection.close().unwrap();
}
