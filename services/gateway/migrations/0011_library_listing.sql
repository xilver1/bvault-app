-- Library and playlist listings (Android milestone M4).

-- When a track joined the playlist, so members can be listed in a stable,
-- meaningful order. Existing rows all get the migration time; the listing query
-- falls back to the library's own added_at to order those.
alter table playlist_tracks
    add column added_at timestamptz not null default now();

-- "Latest job for each of these hashes", asked once per listed page.
create index jobs_latest_by_key on jobs (kind, dedup_key, id desc);
