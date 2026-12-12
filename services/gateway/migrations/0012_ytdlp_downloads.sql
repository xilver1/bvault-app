-- Downloads a client can list and file into playlists (Android milestone M12a).

-- What a finished job produced, e.g. { "hash": "..." } for yt_dlp_ingest.
-- Null for analysis jobs and for anything that finished before this migration.
alter table jobs add column result jsonb;

-- Playlists the track joins once its download succeeds. Kept here rather than in
-- the payload because asking for a URL that is already in flight returns the same
-- job, and the second request may name another playlist.
create table job_playlists (
    job_id      bigint not null references jobs (id) on delete cascade,
    playlist_id uuid   not null references playlists (id) on delete cascade,
    primary key (job_id, playlist_id)
);

-- "This user's downloads", polled while any of them is in progress.
create index jobs_ytdlp_by_user on jobs ((payload ->> 'user_id'))
    where kind = 'yt_dlp_ingest';
