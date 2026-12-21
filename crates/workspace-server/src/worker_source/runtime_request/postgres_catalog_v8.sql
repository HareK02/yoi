-- Absence is not a generation. Retain pre-upgrade values and require a
-- nonempty ID only when a generation is actually known and recorded.
ALTER TABLE core_worker_launch_bindings ALTER COLUMN runtime_binding_id DROP NOT NULL;
