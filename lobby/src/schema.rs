// @generated automatically by Diesel CLI.

pub mod sql_types {
    #[derive(diesel::sql_types::SqlType)]
    #[diesel(postgres_type(name = "apworld"))]
    pub struct Apworld;

    #[derive(diesel::sql_types::SqlType)]
    #[diesel(postgres_type(name = "validation_status"))]
    pub struct ValidationStatus;
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::db::types::sql::*;

    api_tokens (id) {
        id -> Uuid,
        user_id -> Int8,
        token_hash -> Bytea,
        label -> Text,
        created_at -> Timestamp,
        last_used_at -> Timestamp,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::db::types::sql::*;

    discord_users (id) {
        id -> Int8,
        username -> Varchar,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::db::types::sql::*;

    generations (room_id) {
        room_id -> SqlRoomId,
        job_id -> Uuid,
        status -> Varchar,
        created_at -> Timestamp,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::db::types::sql::*;

    room_info (room_id) {
        room_id -> SqlRoomId,
        host -> Varchar,
        port -> Int4,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::db::types::sql::*;

    room_review_filters (id) {
        id -> Int4,
        room_id -> SqlRoomId,
        filter -> Jsonb,
        position -> Int4,
        enabled -> Bool,
        last_edited_by -> Int8,
        last_edited_by_name -> Varchar,
        last_edited_at -> Timestamp,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::db::types::sql::*;

    room_templates (id) {
        id -> SqlRoomTemplateId,
        name -> Varchar,
        close_date -> Timestamp,
        description -> Text,
        room_url -> Varchar,
        author_id -> Int8,
        yaml_validation -> Bool,
        allow_unsupported -> Bool,
        yaml_limit_per_user -> Nullable<Int4>,
        yaml_limit_bypass_list -> Array<Int8>,
        manifest -> Jsonb,
        show_apworlds -> Bool,
        created_at -> Timestamp,
        updated_at -> Timestamp,
        global -> Bool,
        tpl_name -> Varchar,
        allow_invalid_yamls -> Bool,
        meta_file -> Text,
        is_bundle_room -> Bool,
        locked -> Bool,
        ap_version -> Nullable<Text>,
        reviewer_list -> Array<Int8>,
        discord_guild_id -> Nullable<Int8>,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::db::types::sql::*;

    rooms (id) {
        id -> SqlRoomId,
        name -> Varchar,
        close_date -> Timestamp,
        description -> Text,
        room_url -> Varchar,
        author_id -> Int8,
        yaml_validation -> Bool,
        allow_unsupported -> Bool,
        yaml_limit_per_user -> Nullable<Int4>,
        yaml_limit_bypass_list -> Array<Int8>,
        manifest -> Jsonb,
        show_apworlds -> Bool,
        created_at -> Timestamp,
        updated_at -> Timestamp,
        from_template_id -> Nullable<SqlRoomTemplateId>,
        allow_invalid_yamls -> Bool,
        meta_file -> Text,
        is_bundle_room -> Bool,
        locked -> Bool,
        ap_version -> Text,
        reviewer_list -> Array<Int8>,
        review_disabled_builtins -> Array<Text>,
        discord_guild_id -> Nullable<Int8>,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::db::types::sql::*;

    yaml_guild_checks (yaml_id) {
        yaml_id -> SqlYamlId,
        room_id -> SqlRoomId,
        guild_id -> Int8,
        owner_id -> Int8,
        status -> Text,
        checked_at -> Timestamp,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::db::types::sql::*;

    yaml_review_comments (id) {
        id -> Int4,
        yaml_id -> SqlYamlId,
        room_id -> SqlRoomId,
        author_id -> Int8,
        author_name -> Varchar,
        content -> Text,
        created_at -> Timestamp,
        edited_at -> Nullable<Timestamp>,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::db::types::sql::*;

    yaml_review_marks (yaml_id) {
        yaml_id -> SqlYamlId,
        room_id -> SqlRoomId,
        status -> Text,
        content_sha256 -> Text,
        marked_by -> Int8,
        marked_by_name -> Varchar,
        marked_at -> Timestamp,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::db::types::sql::*;
    use super::sql_types::ValidationStatus;
    use super::sql_types::Apworld;

    yamls (id) {
        id -> SqlYamlId,
        room_id -> SqlRoomId,
        content -> Text,
        player_name -> Varchar,
        game -> Varchar,
        owner_id -> Int8,
        features -> Jsonb,
        created_at -> Timestamp,
        updated_at -> Timestamp,
        validation_status -> ValidationStatus,
        apworlds -> Array<Apworld>,
        last_validation_time -> Timestamp,
        last_error -> Nullable<Text>,
        patch -> Nullable<Varchar>,
        bundle_id -> SqlBundleId,
        password -> Nullable<Varchar>,
        edited_content -> Nullable<Text>,
        last_edited_by -> Nullable<Int8>,
        last_edited_by_name -> Nullable<Varchar>,
        last_edited_at -> Nullable<Timestamp>,
        location_counts -> Nullable<Jsonb>,
    }
}

diesel::joinable!(api_tokens -> discord_users (user_id));
diesel::joinable!(generations -> rooms (room_id));
diesel::joinable!(room_info -> rooms (room_id));
diesel::joinable!(room_review_filters -> rooms (room_id));
diesel::joinable!(room_templates -> discord_users (author_id));
diesel::joinable!(rooms -> discord_users (author_id));
diesel::joinable!(rooms -> room_templates (from_template_id));
diesel::joinable!(yaml_guild_checks -> rooms (room_id));
diesel::joinable!(yaml_guild_checks -> yamls (yaml_id));
diesel::joinable!(yaml_review_comments -> rooms (room_id));
diesel::joinable!(yaml_review_comments -> yamls (yaml_id));
diesel::joinable!(yaml_review_marks -> rooms (room_id));
diesel::joinable!(yaml_review_marks -> yamls (yaml_id));
diesel::joinable!(yamls -> discord_users (owner_id));
diesel::joinable!(yamls -> rooms (room_id));

diesel::allow_tables_to_appear_in_same_query!(
    api_tokens,
    discord_users,
    generations,
    room_info,
    room_review_filters,
    room_templates,
    rooms,
    yaml_guild_checks,
    yaml_review_comments,
    yaml_review_marks,
    yamls,
);
