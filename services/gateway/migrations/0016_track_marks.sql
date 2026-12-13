-- Hot cues and beat grid corrections (Android milestones M19 and M20): what each user
-- puts on top of a track's analysis, which is shared and never changes.
create table track_marks (
    user_id uuid    not null,
    hash    text    not null,
    -- Raised by each change, so that one made on an older version can be told apart.
    version integer not null,
    marks   jsonb   not null,
    primary key (user_id, hash),
    foreign key (user_id, hash) references user_tracks (user_id, hash) on delete cascade
);
