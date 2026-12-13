-- Soulseek (Android milestones M15 and M16): finding music and downloading it are two
-- kinds of job, since the user chooses in between.
alter type job_kind add value if not exists 'soulseek_search';
alter type job_kind add value if not exists 'soulseek_download';

-- "This user's downloads" now come from several sources, and their searches are
-- listed too.
drop index jobs_ytdlp_by_user;
create index jobs_by_user on jobs ((payload ->> 'user_id'), kind)
    where payload ->> 'user_id' is not null;
