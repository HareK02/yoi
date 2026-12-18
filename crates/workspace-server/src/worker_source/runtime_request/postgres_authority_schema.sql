-- Shared catalog authority used by Runtime binding writes. These are the
-- accounts, users, activation issuances and Workspaces themselves, not a
-- projection of authorization or a separate Runtime-owned identity store.
CREATE TABLE accounts (
    account_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('user', 'organization')),
    handle TEXT NOT NULL,
    display_name TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE (kind, handle)
);

CREATE TABLE users (
    user_id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL UNIQUE REFERENCES accounts(account_id) ON DELETE CASCADE,
    handle TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE workspaces (
    workspace_id TEXT PRIMARY KEY,
    display_name TEXT NOT NULL,
    state TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    owner_account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE RESTRICT
);

CREATE TABLE user_activations (
    user_id TEXT PRIMARY KEY REFERENCES users(user_id) ON DELETE CASCADE,
    issuance_id TEXT NOT NULL UNIQUE,
    code_hash TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    failed_attempts INTEGER NOT NULL DEFAULT 0 CHECK (failed_attempts BETWEEN 0 AND 5)
);

-- Runtime catalog writers lock Workspace -> account -> user -> binding.
-- Issuance takes the conflicting user lock BEFORE writing the pending row,
-- including INSERT ... ON CONFLICT reissue. The FK's KEY SHARE alone would
-- not conflict. Association is immutable; updating issuance fields or removing
-- a pending row cannot introduce pending status for another user. This is a
-- storage fence, not an operation that puts an active user into activation.
CREATE FUNCTION fence_user_activation_issuance() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF NEW.user_id IS DISTINCT FROM OLD.user_id THEN
            RAISE EXCEPTION USING ERRCODE = 'check_violation',
                MESSAGE = 'activation user cannot change';
        END IF;
        RETURN NEW;
    END IF;
    PERFORM 1 FROM users WHERE user_id = NEW.user_id FOR NO KEY UPDATE;
    IF NOT FOUND THEN
        RAISE EXCEPTION USING ERRCODE = 'foreign_key_violation',
            MESSAGE = 'activation requires an existing user';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER user_activation_issuance_fence
    BEFORE INSERT OR UPDATE OF user_id ON user_activations
    FOR EACH ROW EXECUTE FUNCTION fence_user_activation_issuance();
