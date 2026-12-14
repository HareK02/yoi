CREATE TABLE typed_ticket_assignment_comment_inputs (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    event_index INTEGER NOT NULL,
    assignment_id TEXT NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY(workspace_id, ticket_id, event_index),
    FOREIGN KEY(workspace_id, ticket_id, event_index)
        REFERENCES typed_ticket_events(workspace_id, ticket_id, event_index)
);
CREATE TRIGGER typed_ticket_assignment_comment_inputs_no_replace BEFORE INSERT ON typed_ticket_assignment_comment_inputs
WHEN EXISTS(SELECT 1 FROM typed_ticket_assignment_comment_inputs i WHERE i.workspace_id=NEW.workspace_id
    AND i.ticket_id=NEW.ticket_id AND i.event_index=NEW.event_index)
BEGIN SELECT RAISE(ABORT,'Ticket assignment comment sent input cannot be replaced'); END;
CREATE TRIGGER typed_ticket_assignment_comment_inputs_no_update BEFORE UPDATE ON typed_ticket_assignment_comment_inputs
BEGIN SELECT RAISE(ABORT,'Ticket assignment comment sent input is immutable'); END;
CREATE TRIGGER typed_ticket_assignment_comment_inputs_no_delete BEFORE DELETE ON typed_ticket_assignment_comment_inputs
BEGIN SELECT RAISE(ABORT,'Ticket assignment comment sent input is immutable'); END;
