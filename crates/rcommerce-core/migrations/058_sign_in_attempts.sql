-- Sign-in attempts of customers and staff, with their place and risk score, for the
-- suspicious sign-in checks and the "recent sign-ins" lists. Kept 90 days; the
-- address is shortened to its /24 (IPv4) or /48 (IPv6) network after 30.
CREATE TABLE IF NOT EXISTS sign_in_attempts (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    customer_id UUID NOT NULL REFERENCES customers(id) ON DELETE CASCADE,
    at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    ip VARCHAR(64) NOT NULL,
    ip_shortened BOOLEAN NOT NULL DEFAULT false,
    -- from the client's signed device token; NULL when it sent none or an invalid one
    device_id UUID,
    user_agent VARCHAR(256),
    -- from the GeoIP database; NULL when the address is not in it
    country CHAR(2),
    city VARCHAR(100),
    latitude DOUBLE PRECISION,
    longitude DOUBLE PRECISION,
    -- the methods used (`pwd`, `pwd+otp`, `hwk+user`), once the sign-in ended
    method VARCHAR(32),
    -- succeeded, wrong_password, wrong_second_step, refused
    result VARCHAR(32) NOT NULL,
    recovery_code BOOLEAN NOT NULL DEFAULT false,
    risk INT NOT NULL DEFAULT 0,
    level VARCHAR(8) NOT NULL DEFAULT 'low',
    -- the checks that fired: [{"check": "new_device", "score": 25}, ...]
    flags JSONB NOT NULL DEFAULT '[]'::jsonb,
    staff BOOLEAN NOT NULL DEFAULT false,
    -- SHA-256 (hex) of the "This wasn't me" link e-mailed about a risky sign-in
    disown_token_hash VARCHAR(64),
    -- when the owner used that link (it works once)
    disowned_at TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS idx_sign_in_attempts_customer ON sign_in_attempts (customer_id, at DESC);
CREATE INDEX IF NOT EXISTS idx_sign_in_attempts_high ON sign_in_attempts (at DESC) WHERE level = 'high';
CREATE INDEX IF NOT EXISTS idx_sign_in_attempts_at ON sign_in_attempts (at);
CREATE UNIQUE INDEX IF NOT EXISTS idx_sign_in_attempts_disown
    ON sign_in_attempts (disown_token_hash) WHERE disown_token_hash IS NOT NULL;
