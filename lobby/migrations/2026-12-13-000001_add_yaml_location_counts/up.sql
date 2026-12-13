-- How many locations the YAML has in each game it can roll, by game name, as the validation
-- worker counted them: `{"Celeste (Open World)": 233}`. One roll of its options, so a YAML with
-- random options can get another count the next time it's validated. NULL when it wasn't
-- validated, failed, or was validated by a worker that didn't count: the count goes with the
-- validation status, and is set and cleared with it.
ALTER TABLE yamls ADD COLUMN location_counts JSONB;
