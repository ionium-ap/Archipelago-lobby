-- The Discord server a room's uploaders are expected to be in. When it's set, the Discord bot
-- checks each YAML's owner against it, and the room's review tab shows who isn't a member.
-- Rooms made from a template start with the template's server.
ALTER TABLE rooms ADD COLUMN discord_guild_id BIGINT;
ALTER TABLE room_templates ADD COLUMN discord_guild_id BIGINT;

-- What the Discord bot found when it last checked a YAML's owner. A check is about the server
-- and the owner it names: once the room's server or the YAML's owner changes, it no longer
-- applies and the YAML is checked again. A YAML without a row hasn't been checked.
--
-- `bot_not_in_guild` and `author_not_in_guild` say why the bot couldn't check: it isn't in the
-- server itself, or the room's author isn't, and the bot doesn't tell anyone about a server's
-- members unless the room's author is one of them.
CREATE TABLE yaml_guild_checks (
    yaml_id UUID PRIMARY KEY REFERENCES yamls(id) ON DELETE CASCADE,
    room_id UUID NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
    guild_id BIGINT NOT NULL,
    owner_id BIGINT NOT NULL,
    status TEXT NOT NULL CHECK (status IN (
        'member', 'not_member', 'pending', 'bot_not_in_guild', 'author_not_in_guild'
    )),
    checked_at TIMESTAMP NOT NULL DEFAULT now()
);

CREATE INDEX yaml_guild_checks_room_id ON yaml_guild_checks (room_id);
