-- Tokens that tools, such as apps and scripts on the user's computer, log in with. A user gets one
-- by confirming the tool's login in their browser (see views/auth.rs). Only a hash of each token
-- is kept. A token can only read, and stops working once it hasn't been used for 90 days.
CREATE TABLE api_tokens (
    id UUID PRIMARY KEY DEFAULT uuid_generate_v4(),
    user_id BIGINT NOT NULL REFERENCES discord_users(id) ON DELETE CASCADE,
    token_hash BYTEA NOT NULL UNIQUE,
    label TEXT NOT NULL,
    created_at TIMESTAMP NOT NULL DEFAULT now(),
    last_used_at TIMESTAMP NOT NULL DEFAULT now()
);

CREATE INDEX api_tokens_user_id ON api_tokens (user_id);
