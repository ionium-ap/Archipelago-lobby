DROP TABLE yaml_guild_checks;
ALTER TABLE room_templates DROP COLUMN discord_guild_id;
ALTER TABLE rooms DROP COLUMN discord_guild_id;
