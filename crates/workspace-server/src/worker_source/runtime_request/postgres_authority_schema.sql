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

CREATE TABLE hosting_administrators (
    user_id TEXT PRIMARY KEY REFERENCES users(user_id) ON DELETE CASCADE,
    created_at TEXT NOT NULL
);

CREATE TABLE api_tokens (
    token_id TEXT PRIMARY KEY,
    token_hash TEXT NOT NULL UNIQUE,
    user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    label TEXT NOT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT,
    revoked_at TEXT,
    last_used_at TEXT
);

CREATE TABLE passkey_credentials (
    credential_id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    public_key_cose TEXT NOT NULL,
    transports_json TEXT,
    sign_count BIGINT NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    last_used_at TEXT
);

CREATE TABLE passkey_metadata (
    credential_id TEXT PRIMARY KEY REFERENCES passkey_credentials(credential_id) ON DELETE CASCADE,
    key_reference TEXT NOT NULL UNIQUE DEFAULT replace(gen_random_uuid()::text, '-', ''),
    normal_login_verified_at TEXT
);

CREATE FUNCTION insert_passkey_metadata() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO passkey_metadata(credential_id) VALUES (NEW.credential_id);
    RETURN NEW;
END;
$$;

CREATE TRIGGER passkey_metadata_insert
    AFTER INSERT ON passkey_credentials
    FOR EACH ROW EXECUTE FUNCTION insert_passkey_metadata();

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
-- even for INSERT ... ON CONFLICT. The FK's KEY SHARE alone would not conflict.
-- Reissue, attempts and completion take the same conflicting user lock before
-- touching an existing pending row. Association is immutable.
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
