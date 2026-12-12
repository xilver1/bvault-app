-- Sessions a user can recognise and revoke (Android milestone M3).

alter table sessions
    -- Public handle: the primary key is the token's fingerprint, which no
    -- response should carry.
    add column id           uuid        not null default gen_random_uuid(),
    -- As named by the client at login, e.g. "Google Pixel 8". Null for the CLI.
    add column device_name  text,
    add column last_seen_at timestamptz not null default now();

create unique index sessions_id on sessions (id);
