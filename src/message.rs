use serde_json::Value;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Target {
    User(String),
    Group(String),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Reply {
    pub(crate) target: Target,
    pub(crate) content: String,
    pub(crate) msg_id: String,
}

fn nonblank(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.trim().is_empty())
}

fn sender_openid<'a>(author: &'a Value, field: &str) -> Option<&'a str> {
    // v2 author.id is also the sender's OpenID, but must not mask an invalid scoped ID.
    author
        .get(field)
        .or_else(|| author.get("id"))
        .and_then(nonblank)
}

fn display_name<'a>(event: &str, author: &'a Value) -> Option<&'a str> {
    let fields: &[&str] = match event {
        "C2C_MESSAGE_CREATE" => &["username", "nickname"],
        "GROUP_AT_MESSAGE_CREATE" => &["username", "member_nickname", "nickname"],
        _ => return None,
    };
    Some(
        fields
            .iter()
            .find_map(|&field| author.get(field).and_then(nonblank))
            .map(str::trim)
            .unwrap_or("平台未提供"),
    )
}

fn log_field(text: &str) -> String {
    let mut field = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            field.extend(ch.escape_default());
        } else {
            field.push(ch);
        }
    }
    field
}

pub(crate) fn received_log_line(event: &str, data: &Value) -> Option<String> {
    let name = display_name(event, &data["author"])?;
    let content = data["content"].as_str().unwrap_or_default();
    Some(format!(
        "{} 收到 [{}] 消息 [{}]",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        log_field(name),
        log_field(content)
    ))
}

enum IdCommand {
    Summary,
    Raw,
}

fn id_command(content: &str, bot_id: Option<&str>) -> Option<IdCommand> {
    let content = content.trim();
    let command = if let Some(rest) = content.strip_prefix("<@") {
        let id = bot_id.filter(|s| !s.trim().is_empty())?;
        let (mention, command) = rest.split_once('>')?;
        if mention != id && mention.strip_prefix('!') != Some(id) {
            return None;
        }
        command
    } else {
        content
    };
    let mut words = command.split_whitespace();
    match (words.next(), words.next(), words.next()) {
        (Some("/id"), None, None) => Some(IdCommand::Summary),
        (Some("/id"), Some("raw"), None) => Some(IdCommand::Raw),
        _ => None,
    }
}

pub(crate) fn id_reply(event: &str, data: &Value, bot_id: Option<&str>) -> Option<Reply> {
    let content = data.get("content")?.as_str()?;
    let msg_id = data.get("id").and_then(nonblank)?;
    let author = &data["author"];
    let (command, target) = match event {
        "C2C_MESSAGE_CREATE" => (
            id_command(content, None)?,
            Target::User(sender_openid(author, "user_openid")?.to_owned()),
        ),
        "GROUP_AT_MESSAGE_CREATE" => (
            id_command(content, bot_id)?,
            Target::Group(data.get("group_openid").and_then(nonblank)?.to_owned()),
        ),
        _ => return None,
    };
    let content = match (command, &target) {
        (IdCommand::Raw, _) => data.to_string(),
        (IdCommand::Summary, Target::User(user)) => {
            let name = display_name(event, author)?;
            format!("OpenID：{user}\n用户名：{name}")
        }
        (IdCommand::Summary, Target::Group(group)) => {
            let member = author.get("member_openid").and_then(nonblank);
            let user = author.get("id").and_then(nonblank);
            if member.is_none() && user.is_none() {
                return None;
            }
            let member = member.unwrap_or("平台未提供");
            let user = user.unwrap_or("平台未提供");
            let name = display_name(event, author)?;
            format!(
                "用户名：{name}\n用户 OpenID：{user}\n成员 OpenID：{member}\n群组 OpenID：{group}"
            )
        }
    };
    Some(Reply {
        target,
        content,
        msg_id: msg_id.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const C2C: &str = "C2C_MESSAGE_CREATE";
    const GROUP: &str = "GROUP_AT_MESSAGE_CREATE";

    fn message() -> Value {
        json!({
            "id": "message", "content": " \t/id\n", "group_openid": "group",
            "author": {"user_openid": "user", "member_openid": "member"}
        })
    }

    #[test]
    fn received_message_logs_include_local_timestamp_name_and_raw_text() {
        for (event, data, expected) in [
            (
                C2C,
                json!({"author": {"username": "小明"}, "content": "你好"}),
                "[小明] 消息 [你好]",
            ),
            (
                GROUP,
                json!({"author": {"member_nickname": "阿青"}, "content": " /id "}),
                "[阿青] 消息 [ /id ]",
            ),
            (
                C2C,
                json!({"author": {"member_nickname": "仅群聊可用"}}),
                "[平台未提供] 消息 []",
            ),
        ] {
            let line = received_log_line(event, &data).unwrap();
            let (timestamp, text) = line.split_once(" 收到 ").unwrap();
            assert_eq!(timestamp.len(), 19);
            chrono::NaiveDateTime::parse_from_str(timestamp, "%Y-%m-%d %H:%M:%S").unwrap();
            assert_eq!(text, expected);
        }
        assert!(received_log_line("READY", &message()).is_none());
    }

    #[test]
    fn received_log_escapes_controls_without_changing_printable_text() {
        let data =
            json!({"author": {"username": "小\r明"}, "content": "你好，\"QQ\"\n第二行\u{1b}"});
        let line = received_log_line(C2C, &data).unwrap();
        assert!(line.ends_with(r#" 收到 [小\r明] 消息 [你好，"QQ"\n第二行\u{1b}]"#));
    }

    #[test]
    fn private_reply_uses_sender_and_optional_username() {
        let mut data = message();
        let reply = id_reply(C2C, &data, None).unwrap();
        assert_eq!(reply.target, Target::User("user".into()));
        assert_eq!(reply.msg_id, "message");
        assert_eq!(reply.content, "OpenID：user\n用户名：平台未提供");

        data["author"]["username"] = json!("小林");
        data["author"]["nickname"] = json!("昵称");
        assert_eq!(
            id_reply(C2C, &data, None).unwrap().content,
            "OpenID：user\n用户名：小林"
        );
    }

    #[test]
    fn group_reply_keeps_group_member_and_author_ids_distinct() {
        let mut data = message();
        data["author"]["id"] = json!("group-user");
        data["author"]["username"] = json!(" \t");
        data["author"]["nickname"] = json!("阿青");
        for (content, bot_id) in [
            (" /id ", None),
            (" \n<@42>\t/id ", Some("42")),
            ("<@!42>/id", Some("42")),
        ] {
            data["content"] = json!(content);
            let reply = id_reply(GROUP, &data, bot_id).unwrap();
            assert_eq!(reply.target, Target::Group("group".into()));
            assert_eq!(reply.msg_id, "message");
            assert_eq!(
                reply.content,
                "用户名：阿青\n用户 OpenID：group-user\n成员 OpenID：member\n群组 OpenID：group"
            );
        }
    }

    #[test]
    fn group_does_not_substitute_other_ids_for_missing_author_id() {
        let mut data = message();
        data["author"]["union_openid"] = json!("union");
        for value in [None, Some(Value::Null), Some(json!(" ")), Some(json!(42))] {
            if let Some(value) = value {
                data["author"]["id"] = value;
            }
            let reply = id_reply(GROUP, &data, None).unwrap();
            assert_eq!(reply.target, Target::Group("group".into()));
            assert_eq!(
                reply.content,
                "用户名：平台未提供\n用户 OpenID：平台未提供\n成员 OpenID：member\n群组 OpenID：group"
            );
        }
    }

    #[test]
    fn member_nickname_is_group_only_and_follows_username() {
        let mut data = message();
        data["author"]["member_nickname"] = json!("群昵称");
        data["author"]["nickname"] = json!("昵称");
        for (event, username, expected) in [
            (GROUP, "小林", "用户名：小林"),
            (GROUP, " ", "用户名：群昵称"),
            (C2C, " ", "用户名：昵称"),
        ] {
            data["author"]["username"] = json!(username);
            let reply = id_reply(event, &data, None).unwrap();
            assert!(reply.content.lines().any(|line| line == expected));
        }
    }

    #[test]
    fn private_reply_keeps_author_id_as_a_fallback() {
        let mut data = message();
        data["author"]["id"] = json!("fallback");
        assert_eq!(
            id_reply(C2C, &data, None).unwrap().target,
            Target::User("user".into())
        );
        data["author"]
            .as_object_mut()
            .unwrap()
            .remove("user_openid");
        let reply = id_reply(C2C, &data, None).unwrap();
        assert_eq!(reply.target, Target::User("fallback".into()));
        assert_eq!(reply.content, "OpenID：fallback\n用户名：平台未提供");
        for invalid in [Value::Null, json!(" "), json!(42)] {
            data["author"]["user_openid"] = invalid;
            assert!(id_reply(C2C, &data, None).is_none());
        }
    }

    #[test]
    fn group_does_not_copy_author_id_into_missing_member_field() {
        let mut data = message();
        data["author"] = json!({"id": "group-user"});
        let reply = id_reply(GROUP, &data, None).unwrap();
        assert_eq!(
            reply.content,
            "用户名：平台未提供\n用户 OpenID：group-user\n成员 OpenID：平台未提供\n群组 OpenID：group"
        );
    }

    #[test]
    fn raw_returns_the_message_body_to_its_source() {
        for (event, bot_id, data, target) in [
            (
                C2C,
                None,
                json!({
                    "id": "dm-msg", "content": " /id  raw\t", "author": {"user_openid": "user"},
                    "attachments": [{"filename": "文档.txt"}], "extra": [null, 42, true]
                }),
                Target::User("user".into()),
            ),
            (
                GROUP,
                Some("42"),
                json!({
                    "id": "group-msg", "content": "<@42>/id raw", "group_openid": "group",
                    "message_scene": {"ext": ["test=value"]}
                }),
                Target::Group("group".into()),
            ),
            (
                GROUP,
                None,
                json!({"id": "plain-msg", "content": " /id raw", "group_openid": "group"}),
                Target::Group("group".into()),
            ),
        ] {
            let reply = id_reply(event, &data, bot_id).unwrap();
            assert_eq!(reply.target, target);
            assert_eq!(reply.msg_id, data["id"].as_str().unwrap());
            assert_eq!(serde_json::from_str::<Value>(&reply.content).unwrap(), data);
        }
    }

    #[test]
    fn raw_still_requires_the_reply_target_and_original_message_id() {
        for (event, data) in [
            (
                C2C,
                json!({"id": "msg", "content": "/id raw", "author": {"username": "小林"}}),
            ),
            (
                GROUP,
                json!({"id": "msg", "content": "/id raw", "author": {"member_openid": "not-a-group"}}),
            ),
            (
                GROUP,
                json!({"content": "/id raw", "group_openid": "group"}),
            ),
        ] {
            assert!(id_reply(event, &data, None).is_none());
        }
    }

    #[test]
    fn ignores_other_events_commands_and_mentions() {
        let mut data = message();
        for (event, content, bot_id) in [
            ("AT_MESSAGE_CREATE", "/id", None),
            (C2C, "/help", None),
            (C2C, "/id extra", None),
            (C2C, "/idraw", None),
            (C2C, "/id rawx", None),
            (C2C, "/id raw extra", None),
            (C2C, "<@42> /id raw", Some("42")),
            (GROUP, "<@!7> /id raw", Some("42")),
            ("AT_MESSAGE_CREATE", "/id raw", None),
            (C2C, "<@42> /id", Some("42")),
            (GROUP, "<@!420> /id", Some("42")),
            (GROUP, "<@42> /id", None),
            (GROUP, "<@> /id", Some("")),
            (GROUP, "<@42> /ID", Some("42")),
            (GROUP, "<@42> <@7> /id", Some("42")),
        ] {
            data["content"] = json!(content);
            assert!(id_reply(event, &data, bot_id).is_none());
        }
    }

    #[test]
    fn required_fields_cannot_be_missing_blank_or_non_string() {
        for (event, parent, key) in [
            (C2C, "", "id"),
            (C2C, "", "content"),
            (C2C, "/author", "user_openid"),
            (GROUP, "/author", "member_openid"),
            (GROUP, "", "group_openid"),
        ] {
            let mut data = message();
            data.pointer_mut(parent)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove(key);
            assert!(id_reply(event, &data, None).is_none());
            for invalid in [json!(" \t"), json!(42)] {
                data.pointer_mut(parent).unwrap()[key] = invalid;
                assert!(id_reply(event, &data, None).is_none());
            }
        }
    }
}
