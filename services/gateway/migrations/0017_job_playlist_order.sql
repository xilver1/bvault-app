-- A playlist downloaded a video at a time keeps its order: each track takes its
-- place in the playlist from when it was asked for, not from when it finished.
-- Asked in order, one statement each, so the times increase down the playlist.
alter table job_playlists
    add column filed_at timestamptz not null default clock_timestamp();
