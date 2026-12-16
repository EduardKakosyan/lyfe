-- A goal can read net worth: what every account came to on the last day
-- of the month last ended, in minor units of the currency money's totals
-- are in. Like the other figures, it starts where its reading stood when it
-- was set and needs nothing typed to move.
alter table goals drop constraint goals_reading_check;
alter table goals add constraint goals_reading_check
    check (reading in ('breath_hold', 'weight', 'body_fat', 'study_minutes', 'net_worth', 'exam'));
