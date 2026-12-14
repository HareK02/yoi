-- Reporting commits durable evidence, not an implicit request to a Ticket participant.
CREATE TRIGGER notification_implementation_result AFTER INSERT ON ticket_implementation_results BEGIN
  INSERT INTO notification_sources(workspace_id,ticket_id,input_event_id,role,mr_owner_operation_id,kind,actor,facts_json)
  VALUES(NEW.workspace_id,NEW.ticket_id,'implementation-result:' || NEW.result_id,
    'implementation_result','','implementation_result','worker:' || NEW.runtime_id || '/' || NEW.worker_id,
    json_object('result_id',NEW.result_id,'merge_request_id',json_extract(NEW.request_json,'$.merge_request.merge_request_id')));
  INSERT INTO notification_decisions(source_sequence,workspace_id,delivery_id,disposition,reason,purpose)
  VALUES(last_insert_rowid(),NEW.workspace_id,'implementation-result:' || NEW.result_id,'suppress','no_recipient','result');
END;
