//! Metadata queries. This is the only component with schema knowledge of
//! playlists and the raw-file lookup; the analysis worker never sees it.
//!
//! Note the division of labour around "analyzed": [`Meta::resolve_hashes`]
//! returns *all* member hashes with their raw locations. It does **not** filter
//! out already-analyzed tracks — that filter is `ArtifactStore::exists`, applied
//! by the gateway, because analyzed-ness is a fact about the store, not the DB.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::postgres::PgPool;
use sqlx::types::Json;
use uuid::Uuid;

use crate::model::{Batch, DeviceSession, Marks, Playlist, Session, Track};
use crate::{Error, Result};

/// However much it is used, a session ends this long after login, so a stolen token
/// doesn't live forever.
const SESSION_MAX_AGE_DAYS: i32 = 365;

/// Handle to the metadata database. Cheap to clone — wraps the pool.
#[derive(Clone)]
pub struct Meta {
    pool: PgPool,
}

impl Meta {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Access the underlying PgPool
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    // ---- auth: users + sessions --------------------------------------------

    pub async fn create_user(&self, username: &str, password_hash: &str) -> Result<Uuid> {
        match sqlx::query_as::<_, (Uuid,)>(
            "insert into users (username, password_hash) values ($1, $2) returning id",
        )
        .bind(username)
        .bind(password_hash)
        .fetch_one(&self.pool)
        .await
        {
            Ok((id,)) => Ok(id),
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Err(Error::UsernameTaken),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn find_credentials(&self, username: &str) -> Result<Option<(Uuid, String)>> {
        Ok(sqlx::query_as::<_, (Uuid, String)>(
            "select id, password_hash from users where lower(username) = lower($1)",
        )
        .bind(username)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn create_session(
        &self,
        token_hash: &str,
        user_id: Uuid,
        expires_at: DateTime<Utc>,
        device_name: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "insert into sessions (token_hash, user_id, expires_at, device_name) values ($1, $2, $3, $4)",
        )
        .bind(token_hash)
        .bind(user_id)
        .bind(expires_at)
        .bind(device_name)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The live session behind a token, kept alive by being used: with less than
    /// half of `ttl` left it gets a whole one again, up to [`SESSION_MAX_AGE_DAYS`]
    /// after login. Most requests only read; a session in constant use is written
    /// at most once an hour, for `last_seen_at`.
    pub async fn lookup_session(&self, token_hash: &str, ttl: Duration) -> Result<Option<Session>> {
        let Some((session, due)) = sqlx::query_as::<_, (Uuid, Uuid, DateTime<Utc>, bool)>(
            r#"
            select id, user_id, expires_at,
                   expires_at < least(now() + make_interval(secs => $2 / 2),
                                      created_at + make_interval(days => $3))
                   or last_seen_at < now() - interval '1 hour'
            from sessions
            where token_hash = $1 and expires_at > now()
            "#,
        )
        .bind(token_hash)
        .bind(ttl.as_secs_f64())
        .bind(SESSION_MAX_AGE_DAYS)
        .fetch_optional(&self.pool)
        .await?
        .map(|(id, user_id, expires_at, due)| {
            let session = Session {
                id,
                user_id,
                expires_at,
            };
            (session, due)
        }) else {
            return Ok(None);
        };
        if !due {
            return Ok(Some(session));
        }
        // No row: revoked between the two statements, so it is no session at all.
        Ok(sqlx::query_as::<_, (DateTime<Utc>,)>(
            r#"
            update sessions
            set last_seen_at = now(),
                expires_at = case
                    when expires_at < now() + make_interval(secs => $2 / 2)
                    then greatest(expires_at, least(now() + make_interval(secs => $2),
                                                    created_at + make_interval(days => $3)))
                    else expires_at
                end
            where token_hash = $1
            returning expires_at
            "#,
        )
        .bind(token_hash)
        .bind(ttl.as_secs_f64())
        .bind(SESSION_MAX_AGE_DAYS)
        .fetch_optional(&self.pool)
        .await?
        .map(|(expires_at,)| Session {
            expires_at,
            ..session
        }))
    }

    /// The user's open sessions, most recently used first.
    pub async fn list_sessions(&self, user_id: Uuid) -> Result<Vec<DeviceSession>> {
        Ok(sqlx::query_as(
            r#"
            select id, device_name, created_at, last_seen_at, expires_at
            from sessions
            where user_id = $1 and expires_at > now()
            order by last_seen_at desc, created_at desc
            "#,
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Close one of the user's sessions. False if they have no such session.
    pub async fn revoke_session(&self, user_id: Uuid, id: Uuid) -> Result<bool> {
        let done = sqlx::query("delete from sessions where id = $1 and user_id = $2")
            .bind(id)
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    pub async fn username(&self, user_id: Uuid) -> Result<Option<String>> {
        Ok(
            sqlx::query_scalar("select username from users where id = $1")
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    // ---- auth: YouTube cookies (ciphertext; the gateway holds the key) ------

    pub async fn youtube_cookies(&self, user_id: Uuid) -> Result<Option<Vec<u8>>> {
        Ok(sqlx::query_scalar::<_, Option<Vec<u8>>>(
            "select youtube_cookies from users where id = $1",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?
        .flatten())
    }

    /// Cookies the user just handed over, or `None` to forget them: whatever was
    /// known about the previous ones no longer applies.
    pub async fn set_youtube_cookies(
        &self,
        user_id: Uuid,
        ciphertext: Option<&[u8]>,
    ) -> Result<()> {
        sqlx::query(
            r#"
            update users
            set youtube_cookies = $2, youtube_cookies_expired = false,
                youtube_cookies_checked_at = null
            where id = $1
            "#,
        )
        .bind(user_id)
        .bind(ciphertext)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The same cookies as rotated by YouTube during a download. Says nothing about
    /// whether they still identify the user, and must not bring back cookies that
    /// were removed while the download ran.
    pub async fn refresh_youtube_cookies(&self, user_id: Uuid, ciphertext: &[u8]) -> Result<()> {
        sqlx::query(
            "update users set youtube_cookies = $2 where id = $1 and youtube_cookies is not null",
        )
        .bind(user_id)
        .bind(ciphertext)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Record YouTube's verdict on the user's cookies.
    pub async fn mark_youtube_cookies(&self, user_id: Uuid, expired: bool) -> Result<()> {
        sqlx::query(
            r#"
            update users
            set youtube_cookies_expired = $2, youtube_cookies_checked_at = now()
            where id = $1 and youtube_cookies is not null
            "#,
        )
        .bind(user_id)
        .bind(expired)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// (the cookies were rejected, when that was last known).
    pub async fn youtube_cookie_state(
        &self,
        user_id: Uuid,
    ) -> Result<(bool, Option<DateTime<Utc>>)> {
        Ok(sqlx::query_as(
            r#"
            select youtube_cookies_expired, youtube_cookies_checked_at
            from users where id = $1
            "#,
        )
        .bind(user_id)
        .fetch_one(&self.pool)
        .await?)
    }

    // ---- auth: SoundCloud session (ciphertext; the gateway holds the key) ----

    pub async fn soundcloud_token(&self, user_id: Uuid) -> Result<Option<Vec<u8>>> {
        Ok(sqlx::query_scalar::<_, Option<Vec<u8>>>(
            "select soundcloud_token from users where id = $1",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?
        .flatten())
    }

    /// A session the user just signed in with, or `None` to forget it.
    pub async fn set_soundcloud_token(
        &self,
        user_id: Uuid,
        ciphertext: Option<&[u8]>,
    ) -> Result<()> {
        sqlx::query(
            "update users set soundcloud_token = $2, soundcloud_token_expired = false where id = $1",
        )
        .bind(user_id)
        .bind(ciphertext)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// SoundCloud no longer accepts the stored session.
    pub async fn expire_soundcloud_token(&self, user_id: Uuid) -> Result<()> {
        sqlx::query(
            "update users set soundcloud_token_expired = true where id = $1 and soundcloud_token is not null",
        )
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// (a session is stored, SoundCloud rejected it).
    pub async fn soundcloud_state(&self, user_id: Uuid) -> Result<(bool, bool)> {
        Ok(sqlx::query_as(
            r#"
            select soundcloud_token is not null, soundcloud_token_expired
            from users where id = $1
            "#,
        )
        .bind(user_id)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Book the next turn to ask SoundCloud for an original file, `spacing` after
    /// the last one booked, and say when it is. One statement, so pods racing for
    /// turns each get their own.
    pub async fn book_soundcloud_original(
        &self,
        user_id: Uuid,
        spacing: Duration,
    ) -> Result<DateTime<Utc>> {
        // The update locks the row, so the turn returned is this request's alone.
        Ok(sqlx::query_scalar(
            r#"
            update users
            set soundcloud_next_original = greatest(now(), coalesce(soundcloud_next_original, now())) + $2
            where id = $1
            returning soundcloud_next_original - $2
            "#,
        )
        .bind(user_id)
        .bind(spacing)
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn delete_session(&self, token_hash: &str) -> Result<()> {
        sqlx::query("delete from sessions where token_hash = $1")
            .bind(token_hash)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ---- metadata operations ------------------------------------------------

    pub async fn upsert_track(
        &self,
        user_id: Uuid,
        hash: &str,
        raw_location: &str,
        title: Option<&str>,
        artist: Option<&str>,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;

        sqlx::query(
            r#"
            insert into tracks (hash, raw_location)
            values ($1, $2)
            on conflict (hash) do update
                set raw_location = excluded.raw_location
            "#,
        )
        .bind(hash)
        .bind(raw_location)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            r#"
            insert into user_tracks (user_id, hash, title, artist)
            values ($1, $2, $3, $4)
            on conflict (user_id, hash) do update
                set title = coalesce(excluded.title, user_tracks.title),
                    artist = coalesce(excluded.artist, user_tracks.artist)
            "#,
        )
        .bind(user_id)
        .bind(hash)
        .bind(title)
        .bind(artist)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(())
    }

    /// List a user's tracks, newest first. When `q` is `Some`, filters to titles
    /// containing it (case-insensitive substring). Untitled tracks never match a
    /// search (ilike over NULL is NULL), which is the intended behaviour.
    pub async fn list_tracks(
        &self,
        user_id: Uuid,
        limit: i64,
        offset: i64,
        q: Option<&str>,
    ) -> Result<Vec<Track>> {
        Ok(sqlx::query_as::<_, Track>(
            r#"
            select t.hash, t.raw_location, ut.title, ut.artist, ut.added_at
            from tracks t
            join user_tracks ut on t.hash = ut.hash
            where ut.user_id = $1
              and ($4::text is null or ut.title ilike '%' || $4 || '%')
            -- The hash breaks ties: tracks imported together share a timestamp,
            -- and without a total order offset paging can skip or repeat rows.
            order by ut.added_at desc, t.hash
            limit $2 offset $3
            "#,
        )
        .bind(user_id)
        .bind(limit)
        .bind(offset)
        .bind(q)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn create_playlist(
        &self,
        user_id: Uuid,
        name: &str,
        description: Option<&str>,
        hashes: &[String],
    ) -> Result<Uuid> {
        let mut tx = self.pool.begin().await?;
        let existing: Option<(Uuid,)> =
            sqlx::query_as("select id from playlists where user_id = $1 and name = $2 limit 1")
                .bind(user_id)
                .bind(name)
                .fetch_optional(&mut *tx)
                .await?;

        let id = match existing {
            Some((existing_id,)) => existing_id,
            None => {
                let (new_id,): (Uuid,) = sqlx::query_as(
                    "insert into playlists (user_id, name, description) values ($1, $2, $3) returning id"
                )
                .bind(user_id)
                .bind(name)
                .bind(description)
                .fetch_one(&mut *tx)
                .await?;
                new_id
            }
        };

        sqlx::query(
            "insert into playlist_tracks (playlist_id, hash)
             select $1, unnest($2::text[])
             on conflict do nothing",
        )
        .bind(id)
        .bind(hashes)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(id)
    }

    /// Remember that the track `job_id` will produce belongs in these playlists.
    /// Ids that aren't a playlist of this user are ignored.
    pub async fn add_job_playlists(
        &self,
        user_id: Uuid,
        job_id: i64,
        playlist_ids: &[Uuid],
        at: Option<DateTime<Utc>>,
    ) -> Result<()> {
        sqlx::query(
            "insert into job_playlists (job_id, playlist_id, filed_at)
             select $1, id, coalesce($4, clock_timestamp())
             from playlists where user_id = $2 and id = any($3)
             on conflict do nothing",
        )
        .bind(job_id)
        .bind(user_id)
        .bind(playlist_ids)
        .bind(at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Put the track a job produced in the playlists it was meant for, where it
    /// was asked for rather than where it finished. Safe to repeat. Playlists
    /// deleted meanwhile are gone from `job_playlists` too.
    pub async fn file_job_track(&self, user_id: Uuid, job_id: i64, hash: &str) -> Result<()> {
        sqlx::query(
            "insert into playlist_tracks (playlist_id, hash, added_at)
             select p.id, ut.hash, jp.filed_at
             from job_playlists jp
             join playlists p on p.id = jp.playlist_id and p.user_id = $1
             join user_tracks ut on ut.user_id = $1 and ut.hash = $3
             where jp.job_id = $2
             on conflict do nothing",
        )
        .bind(user_id)
        .bind(job_id)
        .bind(hash)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// `(job_id, playlist id, playlist name)` for each of the given jobs.
    pub async fn job_playlists(
        &self,
        user_id: Uuid,
        job_ids: &[i64],
    ) -> Result<Vec<(i64, Uuid, String)>> {
        Ok(sqlx::query_as(
            "select jp.job_id, p.id, p.name
             from job_playlists jp join playlists p on p.id = jp.playlist_id
             where p.user_id = $1 and jp.job_id = any($2)
             order by p.name",
        )
        .bind(user_id)
        .bind(job_ids)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn delete_playlist(&self, user_id: Uuid, id: Uuid) -> Result<()> {
        sqlx::query("delete from playlists where id = $1 and user_id = $2")
            .bind(id)
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn remove_playlist_tracks(
        &self,
        user_id: Uuid,
        id: Uuid,
        hashes: &[String],
    ) -> Result<()> {
        // First verify ownership
        let exists: Option<(Uuid,)> =
            sqlx::query_as("select id from playlists where id = $1 and user_id = $2")
                .bind(id)
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await?;
        if exists.is_none() {
            return Ok(());
        }

        sqlx::query("delete from playlist_tracks where playlist_id = $1 and hash = any($2)")
            .bind(id)
            .bind(hashes)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn list_playlists(&self, user_id: Uuid) -> Result<Vec<Playlist>> {
        Ok(sqlx::query_as::<_, Playlist>(
            r#"
            select p.id, p.name, p.description, p.created_at, p.updated_at, p.user_id,
                   (select count(*) from playlist_tracks pt
                    join user_tracks ut on ut.hash = pt.hash and ut.user_id = p.user_id
                    where pt.playlist_id = p.id) as track_count
            from playlists p
            where p.user_id = $1
            order by p.created_at desc
            "#,
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn get_playlist(&self, user_id: Uuid, id: Uuid) -> Result<Option<Playlist>> {
        Ok(sqlx::query_as::<_, Playlist>(
            r#"
            select p.id, p.name, p.description, p.created_at, p.updated_at, p.user_id,
                   (select count(*) from playlist_tracks pt
                    join user_tracks ut on ut.hash = pt.hash and ut.user_id = p.user_id
                    where pt.playlist_id = p.id) as track_count
            from playlists p
            where p.id = $1 and p.user_id = $2
            "#,
        )
        .bind(id)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Rename a playlist and/or change its description. `None` leaves a field
    /// as it is; `Some(None)` clears the description. Returns the updated
    /// playlist, or `None` if this user has no such playlist.
    pub async fn update_playlist(
        &self,
        user_id: Uuid,
        id: Uuid,
        name: Option<&str>,
        description: Option<Option<&str>>,
    ) -> Result<Option<Playlist>> {
        // The name check lives in the statement instead of a unique index:
        // databases that predate it may already hold duplicates, and then the
        // index migration would keep the gateway from starting.
        let updated = sqlx::query(
            r#"
            update playlists p
            set name = coalesce($3, p.name),
                description = case when $4 then $5 else p.description end,
                updated_at = now()
            where p.id = $1 and p.user_id = $2
              and ($3::text is null or not exists (
                  select 1 from playlists other
                  where other.user_id = $2 and other.name = $3 and other.id <> $1))
            "#,
        )
        .bind(id)
        .bind(user_id)
        .bind(name)
        .bind(description.is_some())
        .bind(description.flatten())
        .execute(&self.pool)
        .await?
        .rows_affected();

        let playlist = self.get_playlist(user_id, id).await?;
        match playlist {
            // The playlist is there but the update matched nothing: name clash.
            Some(_) if updated == 0 => Err(Error::PlaylistNameTaken),
            found => Ok(found),
        }
    }

    /// Members of a playlist, in the order they were added to it.
    pub async fn playlist_tracks(&self, user_id: Uuid, id: Uuid) -> Result<Vec<Track>> {
        Ok(sqlx::query_as::<_, Track>(
            r#"
            select t.hash, t.raw_location, ut.title, ut.artist, ut.added_at
            from playlist_tracks pt
            join playlists p on p.id = pt.playlist_id
            join tracks t on t.hash = pt.hash
            join user_tracks ut on ut.hash = pt.hash and ut.user_id = p.user_id
            where pt.playlist_id = $1 and p.user_id = $2
            order by pt.added_at, ut.added_at, t.hash
            "#,
        )
        .bind(id)
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Hashes of a playlist, in the order [`Meta::playlist_tracks`] lists them.
    pub async fn playlist_hashes(&self, user_id: Uuid, id: Uuid) -> Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "select pt.hash from playlist_tracks pt
                 join playlists p on p.id = pt.playlist_id
                 join user_tracks ut on ut.hash = pt.hash and ut.user_id = p.user_id
                 where pt.playlist_id = $1 and p.user_id = $2
                 order by pt.added_at, ut.added_at, pt.hash",
        )
        .bind(id)
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(h,)| h).collect())
    }

    /// The user's tracks among these hashes, in no particular order.
    pub async fn tracks_by_hash(&self, user_id: Uuid, hashes: &[String]) -> Result<Vec<Track>> {
        Ok(sqlx::query_as::<_, Track>(
            r#"
            select t.hash, t.raw_location, ut.title, ut.artist, ut.added_at
            from user_tracks ut
            join tracks t on t.hash = ut.hash
            where ut.user_id = $1 and t.hash = any($2)
            "#,
        )
        .bind(user_id)
        .bind(hashes)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn get_track_by_hash(&self, user_id: Uuid, hash: &str) -> Result<Option<Track>> {
        Ok(sqlx::query_as::<_, Track>(
            r#"
            select t.hash, t.raw_location, ut.title, ut.artist, ut.added_at
            from tracks t
            join user_tracks ut on t.hash = ut.hash
            where t.hash = $1 and ut.user_id = $2
            "#,
        )
        .bind(hash)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// A track's marks and their version; zero while there are none.
    pub async fn marks(&self, user_id: Uuid, hash: &str) -> Result<(i32, Marks)> {
        let row: Option<(i32, Json<Marks>)> = sqlx::query_as(
            "select version, marks from track_marks where user_id = $1 and hash = $2",
        )
        .bind(user_id)
        .bind(hash)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map_or_else(Default::default, |(version, Json(marks))| (version, marks)))
    }

    /// Those of many tracks, by hash. Tracks without any are left out.
    pub async fn marks_by_hash(
        &self,
        user_id: Uuid,
        hashes: &[String],
    ) -> Result<HashMap<String, Marks>> {
        let rows: Vec<(String, Json<Marks>)> = sqlx::query_as(
            "select hash, marks from track_marks where user_id = $1 and hash = any($2)",
        )
        .bind(user_id)
        .bind(hashes)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(h, Json(marks))| (h, marks))
            .collect())
    }

    /// Replace a track's marks, if they are still at the version the change was made
    /// on. Returns the new version, or None if someone else got there first.
    pub async fn set_marks(
        &self,
        user_id: Uuid,
        hash: &str,
        version: i32,
        marks: &Marks,
    ) -> Result<Option<i32>> {
        let row: Option<(i32,)> = sqlx::query_as(
            r#"
            insert into track_marks as m (user_id, hash, version, marks)
            values ($1, $2, $3 + 1, $4)
            on conflict (user_id, hash) do update
                set version = m.version + 1, marks = excluded.marks
                where m.version = $3
            returning version
            "#,
        )
        .bind(user_id)
        .bind(hash)
        .bind(version)
        .bind(Json(marks))
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(version,)| version))
    }

    pub async fn resolve_hashes(
        &self,
        user_id: Uuid,
        playlist_ids: &[Uuid],
    ) -> Result<Vec<(String, String)>> {
        Ok(sqlx::query_as::<_, (String, String)>(
            r#"
            select distinct t.hash, t.raw_location
            from playlist_tracks pt
            join playlists p on p.id = pt.playlist_id
            join tracks t on t.hash = pt.hash
            where pt.playlist_id = any($1) and p.user_id = $2
            "#,
        )
        .bind(playlist_ids)
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn create_batch(
        &self,
        user_id: Uuid,
        name: Option<&str>,
        hashes: &[String],
    ) -> Result<Uuid> {
        let (id,): (Uuid,) = sqlx::query_as(
            "insert into batches (user_id, name, hashes) values ($1, $2, $3) returning id",
        )
        .bind(user_id)
        .bind(name)
        .bind(hashes)
        .fetch_one(&self.pool)
        .await?;
        Ok(id)
    }

    pub async fn get_batch(&self, user_id: Uuid, id: Uuid) -> Result<Option<Batch>> {
        Ok(sqlx::query_as::<_, Batch>(
            "select id, name, hashes, created_at, user_id from batches where id = $1 and user_id = $2",
        )
        .bind(id)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?)
    }
}
