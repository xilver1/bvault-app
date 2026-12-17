-- A Spotify playlist imported track by track (Android milestone M18): for each, a
-- check of which YouTube video is the recording and a Soulseek search run side by
-- side; the user then confirms a plan and only what they confirm is downloaded.
alter type job_kind add value if not exists 'youtube_check';

-- A job may wait before it can be claimed: a Soulseek download whose owners are
-- offline tries again later instead of failing.
alter table jobs add column run_after timestamptz;

create table spotify_imports (
    id          uuid        primary key default gen_random_uuid(),
    user_id     uuid        not null references users (id) on delete cascade,
    spotify_id  text        not null,
    title       text        not null,
    -- Where the tracks go, from the first confirmed plan on.
    playlist_id uuid        references playlists (id) on delete set null,
    created_at  timestamptz not null default now()
);
create index spotify_imports_by_user on spotify_imports (user_id, created_at desc);

create table spotify_import_tracks (
    import_id    uuid    not null references spotify_imports (id) on delete cascade,
    -- Its place in the playlist, from 0.
    position     integer not null,
    spotify_id   text    not null,
    -- Title, artists, duration and preview, as Spotify gave them.
    track        jsonb   not null,
    check_job    bigint  references jobs (id) on delete set null,
    search_job   bigint  references jobs (id) on delete set null,
    -- What the user confirmed: {"source": "youtube", "video_id": …} or
    -- {"source": "soulseek", "option": …}. Null until then.
    choice       jsonb,
    download_job bigint  references jobs (id) on delete set null,
    primary key (import_id, position)
);
create index spotify_import_tracks_by_track on spotify_import_tracks (spotify_id);
