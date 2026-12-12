-- Whether YouTube still accepts a user's cookies (Android milestone M12b), so the
-- app can ask for them again instead of letting downloads fail one by one.

alter table users
    add column youtube_cookies_expired    boolean     not null default false,
    -- Last time YouTube's answer told us either way. Null: never put to the test.
    add column youtube_cookies_checked_at timestamptz;
