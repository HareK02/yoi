// Included in store::tests: real reservation, grant and migration transactions on
// isolated SQLite files. No Runtime dispatch or Feature-owner authorization claim.
mod reservation_initialization {
    use super::*;
    use protocol::feature_initialization::FeatureInitialization;
    use server_api::authorization::{
        CoreWorkerExecutionGrant, CoreWorkerGrantSource, PermissionReferenceEncoding,
    };
    use worker_runtime::config_bundle::{
        ConfigBundle, ConfigBundleMetadata, ConfigBundleProvenance,
    };

    struct Fixture {
        _dir: tempfile::TempDir,
        path: std::path::PathBuf,
        store: SqliteWorkspaceStore,
    }

    impl Fixture {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("workspace.db");
            let store = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
            store
                .upsert_workspace(&WorkspaceRecord {
                    workspace_id: "workspace-a".into(),
                    owner_account_id: "owner-account".into(),
                    display_name: "Workspace".into(),
                    state: "active".into(),
                    created_at: "1".into(),
                    updated_at: "1".into(),
                })
                .await
                .unwrap();
            Self {
                _dir: dir,
                path,
                store,
            }
        }

        fn reserve(
            &self,
            key: &str,
            input: &str,
            singleton: Option<&str>,
            data: &FeatureInitializations,
        ) -> Result<WorkerCreateReservation> {
            self.store.reserve_worker_create_with_initialization(
                "workspace-a",
                "runtime-a",
                key,
                input,
                singleton,
                data,
            )
        }
    }

    fn initialization(version: u32, connection: &str) -> FeatureInitializations {
        FeatureInitializations::new(vec![
            FeatureInitialization::encode(
                "test:connection",
                version,
                &serde_json::json!({"connection": connection}),
            )
            .unwrap(),
        ])
        .unwrap()
    }

    fn launch(operation: &str) -> (CoreWorkerExecutionGrant, ConfigBundle) {
        let mut bundle = ConfigBundle {
            metadata: ConfigBundleMetadata {
                id: "frozen-profile".into(),
                digest: String::new(),
                workspace_id: "workspace-a".into(),
                created_at: "1".into(),
                provenance: ConfigBundleProvenance {
                    source: "test".into(),
                    detail: None,
                },
            },
            profiles: vec![],
            declarations: vec![],
            prompt_catalog: None,
            profile_source_archive: None,
            profile_source_archive_handle: None,
        };
        bundle.metadata.digest = bundle.computed_digest();
        let grant = CoreWorkerExecutionGrant {
            grant_id: format!("grant-{operation}"),
            workspace_id: "workspace-a".into(),
            creation_operation_id: operation.into(),
            runtime_id: "runtime-a".into(),
            worker_id: "draft".into(),
            profile: "builtin:coder".into(),
            profile_digest: bundle.computed_digest(),
            assignment: Default::default(),
            reference_encoding: PermissionReferenceEncoding::FeatureSetsV2,
            issuance_ceiling: None,
            source: CoreWorkerGrantSource::Account {
                account_id: "owner-account".into(),
            },
        };
        (grant, bundle)
    }

    #[tokio::test]
    async fn reservation_reopen_reuses_saved_initialization_and_rejects_changed_intent_or_resolution()
     {
        let mut fixture = Fixture::new().await;
        let data = initialization(7, "stable-ref");
        let first = fixture.reserve("create", "intent", None, &data).unwrap();
        fixture.store.with_conn(|conn| {
            let saved: (String, String) = conn.query_row(
                "SELECT request_fingerprint,feature_initialization_json FROM worker_create_reservations WHERE allocation_key='create'", [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(saved.0, "intent", "resolved binding must not rewrite caller intent");
            assert_eq!(serde_json::from_str::<FeatureInitializations>(&saved.1).unwrap(), data);
            Ok(())
        }).unwrap();
        let Fixture { store, _dir, path } = fixture;
        drop(store);
        fixture = Fixture {
            store: SqliteWorkspaceStore::open_for_test(&path).unwrap(),
            _dir,
            path,
        };
        let replay = fixture.reserve("create", "intent", None, &data).unwrap();
        assert_eq!(replay, first);
        assert_eq!(
            fixture
                .store
                .saved_worker_feature_initialization("workspace-a", "create")
                .unwrap(),
            Some(data.clone())
        );
        assert_eq!(
            replay
                .feature_initialization
                .get("test:connection")
                .unwrap()
                .version(),
            7
        );
        assert!(matches!(
            fixture.reserve("create", "changed-intent", None, &data),
            Err(Error::InvalidInput(_))
        ));
        for changed in [
            initialization(8, "stable-ref"),
            initialization(7, "other-ref"),
            FeatureInitializations::default(),
        ] {
            let error = fixture
                .reserve("create", "intent", None, &changed)
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("different resolved Feature initialization"),
                "{error}"
            );
        }
        let other = fixture
            .reserve(
                "other-create",
                "intent",
                None,
                &initialization(8, "stable-ref"),
            )
            .unwrap();
        let same_initialization = fixture
            .reserve("same-initialization", "intent", None, &data)
            .unwrap();
        assert_ne!(
            same_initialization.create_fingerprint,
            other.create_fingerprint
        );
        assert_eq!(
            fixture.reserve("create", "intent", None, &data).unwrap(),
            first
        );
    }

    #[tokio::test]
    async fn manual_singleton_reuse_compares_and_returns_original_initialization() {
        let fixture = Fixture::new().await;
        let data = initialization(2, "subject-connection");
        let first = fixture
            .reserve("manual:first", "intent", Some("subjektiv:test"), &data)
            .unwrap();
        assert_eq!(
            fixture
                .reserve("manual:retry", "intent", Some("subjektiv:test"), &data)
                .unwrap(),
            first
        );
        let error = fixture
            .reserve(
                "manual:drift",
                "intent",
                Some("subjektiv:test"),
                &initialization(3, "subject-connection"),
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("different resolved Feature initialization"),
            "{error}"
        );
        fixture.store.with_conn(|conn| {
            assert_eq!(conn.query_row("SELECT COUNT(*) FROM worker_create_reservations", [], |row| row.get::<_,i64>(0))?, 1);
            assert_eq!(conn.query_row("SELECT generation FROM worker_singleton_owners WHERE singleton_key='subjektiv:test'", [], |row| row.get::<_,i64>(0))?, 1);
            Ok(())
        }).unwrap();
    }

    #[tokio::test]
    async fn core_reservation_replay_preserves_grant_bundle_and_initialization_binding() {
        let fixture = Fixture::new().await;
        let (grant, bundle) = launch("core-create");
        let data = initialization(9, "resolved");
        let reserve = |data: &FeatureInitializations| {
            fixture
                .store
                .reserve_worker_create_with_core_initialization(
                    "workspace-a",
                    "runtime-a",
                    "core-create",
                    "intent",
                    "caller-input",
                    None,
                    &grant,
                    &bundle,
                    data,
                )
        };
        let first = reserve(&data).unwrap();
        assert_eq!(reserve(&data).unwrap(), first);
        let reopened = SqliteWorkspaceStore::open_for_test(&fixture.path).unwrap();
        assert_eq!(
            reopened
                .reserve_worker_create_with_core_initialization(
                    "workspace-a",
                    "runtime-a",
                    "core-create",
                    "intent",
                    "caller-input",
                    None,
                    &grant,
                    &bundle,
                    &data,
                )
                .unwrap(),
            first
        );
        let error = reserve(&initialization(10, "resolved")).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("different resolved Feature initialization"),
            "{error}"
        );
        let (saved_grant, saved_bundle) = fixture
            .store
            .saved_core_worker_launch("workspace-a", "core-create", "caller-input")
            .unwrap()
            .unwrap();
        assert_eq!(saved_grant.worker_id, first.worker_id.to_string());
        assert_eq!(saved_bundle, bundle);
        fixture
            .store
            .with_conn(|conn| {
                assert_eq!(
                    conn.query_row(
                        "SELECT COUNT(*) FROM core_worker_execution_grants",
                        [],
                        |row| row.get::<_, i64>(0)
                    )?,
                    1
                );
                assert_eq!(
                    conn.query_row(
                        "SELECT caller_fingerprint FROM core_worker_launch_bindings",
                        [],
                        |row| row.get::<_, String>(0)
                    )?,
                    "caller-input"
                );
                Ok(())
            })
            .unwrap();
        fixture.store.with_conn(|conn| {
            conn.execute("UPDATE worker_create_reservations SET feature_initialization_json=NULL WHERE allocation_key='core-create'", [])?;
            Ok(())
        }).unwrap();
        let error = fixture
            .store
            .saved_core_worker_launch("workspace-a", "core-create", "caller-input")
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("worker_create_legacy_initialization_missing"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn failed_core_grant_binding_rolls_back_initialization_resource_key_and_singleton() {
        let fixture = Fixture::new().await;
        let (mut grant, bundle) = launch("refused-core");
        grant.source = CoreWorkerGrantSource::Account {
            account_id: "not-owner".into(),
        };
        assert!(
            fixture
                .store
                .reserve_worker_create_with_core_initialization(
                    "workspace-a",
                    "runtime-a",
                    "refused-core",
                    "intent",
                    "caller",
                    Some("subjektiv:test"),
                    &grant,
                    &bundle,
                    &initialization(1, "ref"),
                )
                .is_err()
        );
        fixture
            .store
            .with_conn(|conn| {
                for table in [
                    "worker_create_reservations",
                    "worker_singleton_owners",
                    "core_worker_execution_grants",
                    "core_worker_launch_bindings",
                ] {
                    assert_eq!(
                        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row
                            .get::<_, i64>(0))?,
                        0,
                        "{table}"
                    );
                }
                Ok(())
            })
            .unwrap();
        // A failed completion must not consume the visible Worker key either.
        let first = fixture
            .reserve("after-refusal", "intent", None, &initialization(1, "ref"))
            .unwrap();
        assert_eq!(
            fixture
                .store
                .worker_resource_key(
                    "workspace-a",
                    &RuntimeWorkerRef::new("runtime-a", first.worker_id.to_string())
                )
                .unwrap()
                .as_deref(),
            Some("W-1")
        );
    }

    #[tokio::test]
    async fn tampered_initialization_is_not_replayed_under_the_old_create_fingerprint() {
        let fixture = Fixture::new().await;
        let data = initialization(1, "original");
        fixture.reserve("create", "intent", None, &data).unwrap();
        let changed = initialization(1, "changed");
        fixture.store.with_conn(|conn| {
            conn.execute("UPDATE worker_create_reservations SET feature_initialization_json=?1 WHERE allocation_key='create'", [serde_json::to_string(&changed).unwrap()])?;
            Ok(())
        }).unwrap();
        let error = fixture
            .reserve("create", "intent", None, &changed)
            .unwrap_err();
        assert!(
            error.to_string().contains("fingerprint does not bind"),
            "{error}"
        );
    }

    include!("feature_worker_launch_tests.rs");
}
