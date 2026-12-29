-- SoundCloud with each user's own account (Android milestone M25).

alter table users
    -- The account's `oauth_token`, encrypted like the YouTube cookies.
    add column soundcloud_token         bytea,
    -- SoundCloud no longer accepts it; the app asks the user to sign in again.
    add column soundcloud_token_expired boolean     not null default false,
    -- The first moment another original file may be asked for. SoundCloud gives an
    -- account about 10 a minute; every pod takes its turn from here.
    add column soundcloud_next_original timestamptz;
