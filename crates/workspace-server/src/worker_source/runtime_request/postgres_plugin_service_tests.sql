-- Run against an isolated yoi_catalog with the candidate schema installed.
BEGIN;
INSERT INTO accounts VALUES ('service-owner','user','service-owner','Owner','1','1');
INSERT INTO workspaces VALUES ('service-fixture','Fixture','active','1','1','service-owner');
INSERT INTO workspace_runtime_bindings (workspace_id,runtime_id,display_name,base_url,public_key,
    public_key_fingerprint,binding_id,authentication_mode,created_at,updated_at)
  VALUES ('service-fixture','runtime','Fixture','http://example.invalid','key','fingerprint','binding','workspace_identity','1','1');
INSERT INTO plugin_installations (workspace_id,installation_id,alias,package_id,last_operation)
  VALUES ('service-fixture','plugin','alias','pkg','install');
INSERT INTO plugin_execution_plans (workspace_id,plan_id,actor,operation_key,fingerprint,plan_json,pin_state)
  VALUES ('service-fixture','plan','actor','install','sha256:' || repeat('a',64),'{}','active');

CREATE FUNCTION pg_temp.service_event(n integer, age interval, kind text DEFAULT 'changed')
RETURNS TABLE (sequence bigint, event_id text) LANGUAGE sql AS $$
    INSERT INTO typed_ticket_service_outbox (workspace_id, event_id, ticket_id, event_type, occurred_at,
        domain_event_ref, content_digest, correlation_id, causation_id)
      VALUES ('service-fixture', lpad(to_hex(n),32,'0'),'ticket',kind,
              (clock_timestamp() - age)::text,'ticket:0',repeat('d',64),'corr','cause')
    RETURNING typed_ticket_service_outbox.sequence, typed_ticket_service_outbox.event_id;
$$;

DO $$
DECLARE w text := 'service-fixture';
DECLARE l record;
DECLARE successor record;
DECLARE old_seq bigint;
BEGIN
    SELECT sequence INTO old_seq FROM pg_temp.service_event(1, '31 days');
    ASSERT plugin_service_prune(w, old_seq) = 1;
    ASSERT plugin_service_floor(w) = old_seq AND plugin_service_tail(w) = old_seq;
    SELECT * INTO l FROM plugin_service_acquire(w,'runtime','worker','plugin','plan','service','["changed"]');
    ASSERT (plugin_service_fence(w,l.consumer_id,l.lease_token)).cursor = old_seq;
    BEGIN
        PERFORM plugin_service_acquire(w,'runtime','worker','plugin','plan','service','["changed"]');
        RAISE EXCEPTION 'double acquire succeeded';
    EXCEPTION WHEN SQLSTATE 'YS409' THEN NULL;
    END;
    UPDATE plugin_service_consumers SET lease_until_ms=plugin_service_now_ms() WHERE consumer_id=l.consumer_id;
    BEGIN
        PERFORM plugin_service_fence(w,l.consumer_id,l.lease_token);
        RAISE EXCEPTION 'expired lease fenced';
    EXCEPTION WHEN SQLSTATE 'YS409' THEN NULL;
    END;
    BEGIN
        PERFORM plugin_service_release(w,l.consumer_id,l.lease_token,'runtime','another-worker','binding');
        RAISE EXCEPTION 'wrong worker released';
    EXCEPTION WHEN SQLSTATE 'YS403' THEN NULL;
    END;
    -- A release and its proof are one transaction; injected proof failure must preserve the lease.
    BEGIN
        ALTER TABLE plugin_service_released_proofs ADD CHECK (false);
        PERFORM plugin_service_release(w,l.consumer_id,l.lease_token,'runtime','worker','binding');
        RAISE EXCEPTION 'injected proof failure did not fire';
    EXCEPTION WHEN check_violation THEN NULL;
    END;
    ASSERT (SELECT lease_token=l.lease_token FROM plugin_service_consumers WHERE consumer_id=l.consumer_id);
    PERFORM plugin_service_release(w,l.consumer_id,l.lease_token,'runtime','worker','binding');
    SELECT * INTO successor FROM plugin_service_acquire(w,'runtime','worker','plugin','plan','service','["changed"]');
    ASSERT successor.consumer_id = l.consumer_id AND successor.lease_token <> l.lease_token;
    BEGIN
        PERFORM plugin_service_release(w,l.consumer_id,'unrecorded-token','runtime','worker','binding');
        RAISE EXCEPTION 'unrecorded stale lease released';
    EXCEPTION WHEN SQLSTATE 'YS409' THEN NULL;
    END;
    PERFORM plugin_service_release(w,l.consumer_id,l.lease_token,'runtime','worker','binding');
    ASSERT (plugin_service_fence(w,successor.consumer_id,successor.lease_token)).cursor = old_seq;
    ASSERT (SELECT count(*)=1 FROM plugin_service_released_proofs);
    BEGIN
        DELETE FROM plugin_service_released_proofs WHERE consumer_id=l.consumer_id;
        RAISE EXCEPTION 'proof deleted while owner live';
    EXCEPTION WHEN check_violation THEN NULL;
    END;
    BEGIN
        UPDATE workspace_runtime_bindings SET revoked_at='now' WHERE workspace_id=w;
        PERFORM plugin_service_release(w,l.consumer_id,l.lease_token,'runtime','worker','binding');
        RAISE EXCEPTION 'revoked binding replayed a recorded proof';
    EXCEPTION WHEN SQLSTATE 'YS403' THEN NULL;
    END;
    PERFORM plugin_service_release(w,successor.consumer_id,successor.lease_token,'runtime','worker','binding');
END;
$$;

DO $$
DECLARE w text := 'service-fixture';
DECLARE c plugin_service_consumers;
DECLARE head record;
DECLARE tail record;
DECLARE wrong text;
DECLARE actor text := '["service-owner","owner-user"]';
BEGIN
    SELECT * INTO c FROM plugin_service_consumers WHERE workspace_id=w;
    -- Ignore unsubscribed source events without resetting to the raw tail.
    PERFORM pg_temp.service_event(2,'0 hours','deleted');
    SELECT * INTO head FROM pg_temp.service_event(3,'0 hours');
    SELECT * INTO tail FROM pg_temp.service_event(4,'0 hours');
    wrong := json_build_object('kind','skip','event_id',tail.event_id)::text;
    UPDATE plugin_service_consumers SET pause_reason='queue_full' WHERE consumer_id=c.consumer_id;
    BEGIN
        PERFORM plugin_service_recover(w,c.consumer_id,'queue_full',wrong,'op','fp',actor,'reason');
        RAISE EXCEPTION 'later event skipped';
    EXCEPTION WHEN SQLSTATE 'YS409' THEN NULL;
    END;
    ASSERT NOT EXISTS(SELECT 1 FROM plugin_service_recovery_audit);
    BEGIN
        ALTER TABLE plugin_service_consumers ADD CHECK (pause_reason IS NOT NULL);
        PERFORM plugin_service_recover(w,c.consumer_id,'queue_full','{"kind":"resume"}','op','fp',actor,'reason');
        RAISE EXCEPTION 'injected transition failure did not fire';
    EXCEPTION WHEN check_violation THEN NULL;
    END;
    ASSERT NOT EXISTS(SELECT 1 FROM plugin_service_recovery_audit);
    PERFORM plugin_service_recover(w,c.consumer_id,'queue_full','{"kind":"resume"}','op','fp',actor,'reason');
    ASSERT (SELECT drain_through=tail.sequence AND cursor=c.cursor AND pause_reason IS NULL
        FROM plugin_service_consumers WHERE consumer_id=c.consumer_id);
    UPDATE plugin_service_consumers SET pause_reason='authorization', lease_token='successor',
      lease_until_ms=plugin_service_now_ms()+60000 WHERE consumer_id=c.consumer_id;
    PERFORM plugin_service_recover(w,c.consumer_id,'queue_full','{"kind":"resume"}','op','fp',actor,'reason');
    ASSERT (SELECT pause_reason='authorization' AND lease_token='successor' FROM plugin_service_consumers WHERE consumer_id=c.consumer_id);
    BEGIN
        PERFORM plugin_service_recover(w,c.consumer_id,'queue_full','{"kind":"resume"}','op','changed-fp',actor,'different reason');
        RAISE EXCEPTION 'changed input replayed';
    EXCEPTION WHEN SQLSTATE 'YS409' THEN NULL;
    END;
    BEGIN
        PERFORM plugin_service_recover(w,c.consumer_id,'authorization','{"kind":"resume"}','new-op','fp',actor,'reason');
        RAISE EXCEPTION 'new recovery with a live lease';
    EXCEPTION WHEN SQLSTATE 'YS409' THEN NULL;
    END;
    PERFORM plugin_service_release(w,c.consumer_id,'successor','runtime','worker','binding');
    UPDATE plugin_service_consumers SET current_sequence=head.sequence,current_event_id=head.event_id,
        invocation_id='existing-invocation', attempt=3 WHERE consumer_id=c.consumer_id;
    BEGIN
        PERFORM plugin_service_recover(w,c.consumer_id,'authorization','{"kind":"resume"}','invocation','fp',actor,'reason');
        RAISE EXCEPTION 'invocation effect disposition was presumed';
    EXCEPTION WHEN SQLSTATE 'YS503' THEN NULL;
    END;
    UPDATE plugin_service_consumers SET invocation_id=NULL WHERE consumer_id=c.consumer_id;
    BEGIN
        PERFORM plugin_service_recover(w,c.consumer_id,'authorization','{"kind":"resume"}','missing-invocation','fp',actor,'reason');
        RAISE EXCEPTION 'missing invocation ID was treated as absence of an effect';
    EXCEPTION WHEN SQLSTATE 'YS503' THEN NULL;
    END;
    PERFORM plugin_service_recover(w,c.consumer_id,'authorization',json_build_object('kind','skip','event_id',head.event_id)::text,
      'skip-op','fp',actor,'explicitly abandon');
    ASSERT (SELECT cursor=head.sequence AND current_event_id IS NULL AND invocation_id IS NULL AND attempt=0
        FROM plugin_service_consumers WHERE consumer_id=c.consumer_id);
    BEGIN
        UPDATE plugin_service_consumers SET cursor=c.cursor WHERE consumer_id=c.consumer_id;
        RAISE EXCEPTION 'cursor rewound';
    EXCEPTION WHEN check_violation THEN NULL;
    END;
    BEGIN
        DELETE FROM plugin_service_recovery_audit WHERE operation_key='op';
        RAISE EXCEPTION 'audit purged while workspace live';
    EXCEPTION WHEN check_violation THEN NULL;
    END;
    PERFORM pg_temp.service_event(5,'31 days');
    BEGIN
        PERFORM plugin_service_prune(w,plugin_service_tail(w));
        RAISE EXCEPTION 'retention created a hole';
    EXCEPTION WHEN SQLSTATE 'YS409' THEN NULL;
    END;
    ASSERT plugin_service_floor(w)=c.cursor;
    -- Reproduce the exact head witness saved by an opaque authorization pause.
    -- Pruning must not let Skip target the newer floor or abandon a later event.
    UPDATE plugin_service_consumers SET pause_reason='authorization',
        blocked_event_id=tail.event_id, blocked_sequence=tail.sequence WHERE consumer_id=c.consumer_id;
    UPDATE typed_ticket_service_outbox SET occurred_at=(clock_timestamp()-interval '31 days')::text WHERE workspace_id=w;
    ASSERT plugin_service_prune(w,plugin_service_tail(w))=4;
    PERFORM plugin_service_recover(w,c.consumer_id,'authorization',wrong,'skip-pruned','fp',actor,'abandon pruned head');
    SELECT * INTO c FROM plugin_service_consumers WHERE workspace_id=w;
    ASSERT c.cursor=tail.sequence AND c.blocked_event_id IS NULL AND c.blocked_sequence IS NULL;
    ASSERT plugin_service_backpressure(c) = 'retention_gap';
    UPDATE plugin_service_consumers SET pause_reason='retention_gap' WHERE consumer_id=c.consumer_id;
    PERFORM plugin_service_recover(w,c.consumer_id,'retention_gap','{"kind":"accept_gap"}','gap','fp',actor,'explicit gap');
    ASSERT (SELECT cursor=plugin_service_floor(w) AND pause_reason IS NULL FROM plugin_service_consumers WHERE consumer_id=c.consumer_id);
    PERFORM pg_temp.service_event(n,'0 hours') FROM generate_series(100,365) n;
    SELECT * INTO c FROM plugin_service_consumers WHERE workspace_id=w;
    ASSERT plugin_service_backpressure(c) = 'queue_full';
    UPDATE plugin_service_consumers SET pause_reason='queue_full' WHERE consumer_id=c.consumer_id;
    PERFORM plugin_service_recover(w,c.consumer_id,'queue_full','{"kind":"resume"}','drain','fp',actor,'explicit drain');
    SELECT * INTO c FROM plugin_service_consumers WHERE workspace_id=w;
    ASSERT plugin_service_backpressure(c) IS NULL;
    UPDATE plugin_service_consumers SET cursor=drain_through WHERE consumer_id=c.consumer_id;
    PERFORM pg_temp.service_event(n,'0 hours') FROM generate_series(500,765) n;
    SELECT * INTO c FROM plugin_service_consumers WHERE workspace_id=w;
    ASSERT plugin_service_backpressure(c) = 'queue_full';
    -- Imported pressure retains the pause but not a native stopped-head
    -- witness. Do not reconstruct it, even before retention advances.
    UPDATE plugin_service_consumers SET pause_reason='queue_full' WHERE consumer_id=c.consumer_id;
    SELECT q.sequence,q.event_id INTO head FROM plugin_service_queue(w,c.cursor,c.subscriptions_json::jsonb) q
      ORDER BY q.sequence LIMIT 1;
    BEGIN
        PERFORM plugin_service_recover(w,c.consumer_id,'queue_full',
          json_build_object('kind','skip','event_id',head.event_id)::text,'skip-legacy','fp',actor,'must not infer');
        RAISE EXCEPTION 'retained pause without a witness was allowed to skip';
    EXCEPTION WHEN SQLSTATE 'YS409' THEN NULL;
    END;
    UPDATE typed_ticket_service_outbox SET occurred_at=(clock_timestamp()-interval '31 days')::text
      WHERE workspace_id=w AND sequence<=head.sequence;
    PERFORM plugin_service_prune(w,plugin_service_tail(w));
    ASSERT plugin_service_floor(w)=head.sequence;
    PERFORM plugin_service_recover(w,c.consumer_id,'queue_full','{"kind":"accept_gap"}',
      'legacy-accept-gap','fp',actor,'explicit loss disposition');
    ASSERT (SELECT cursor=head.sequence AND pause_reason IS NULL
        FROM plugin_service_consumers WHERE consumer_id=c.consumer_id);
    ASSERT NOT EXISTS(SELECT 1 FROM plugin_service_recovery_audit WHERE operation_key='skip-legacy');
END;
$$;
ROLLBACK;
