//! 权限规则 v2：用户可配置的 `{action, resource, effect}` 有序规则。
//!
//! 参考 opencode permissions 与 Claude `/permissions`：
//! - 规则按层叠加（全局文件 → 项目文件），**最后一项匹配生效**；
//! - `deny` 在所有模式生效（包括 Auto）；`allow` 只豁免 RequireApproval，
//!   永不升格 Plan 的物理剥离 Deny；`ask` 在 Code/Auto 也强制挂起审批；
//! - 未命中任何规则时返回 `None`，回落到现有模式门与审批记忆，
//!   规则层自身不发明默认策略。
//!
//! 资源通配语义：`*` 匹配任意字符序列（含 `/` 与空串），`?` 匹配单个字符；
//! 匹配大小写不敏感（Windows 优先的桌面应用，路径语义统一）；路径资源的
//! 反斜杠归一为 `/`。shell 资源中 `foo *` 同时匹配无参裸命令 `foo`。

use serde::{Deserialize, Serialize};

use super::command_policy;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionEffect {
    Allow,
    Ask,
    Deny,
}

/// 一条权限规则。`action` 为 `read|edit|shell|webfetch|websearch|mcp|
/// subagent|skill|memory|question|external_directory` 或 `*`（全 action）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRule {
    pub action: String,
    pub resource: String,
    pub effect: PermissionEffect,
}

/// `permissions.json` 文件格式：`{"permissions": [{action, resource, effect}, ...]}`。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PermissionFile {
    #[serde(default)]
    pub permissions: Vec<PermissionRule>,
}

/// 资源规范化：去空白、反斜杠归一、去前导 `./`、小写化（匹配大小写不敏感）。
fn normalize_resource(value: &str) -> String {
    let trimmed = value.trim().replace('\\', "/");
    let stripped = trimmed.strip_prefix("./").unwrap_or(&trimmed);
    stripped.to_lowercase()
}

/// glob 匹配：`*` 任意字符序列（含空串与 `/`），`?` 单字符。输入需已规范化。
fn wildcard_match(pattern: &str, value: &str) -> bool {
    fn inner(p: &[char], v: &[char]) -> bool {
        if p.is_empty() {
            return v.is_empty();
        }
        match p[0] {
            '*' => {
                // 连续 * 折叠；* 可匹配空串或吞掉一个字符后递归。
                let rest = skip_stars(p);
                if rest.is_empty() {
                    return true;
                }
                (0..=v.len()).any(|skip| inner(rest, &v[skip..]))
            }
            '?' => !v.is_empty() && inner(&p[1..], &v[1..]),
            literal => !v.is_empty() && v[0] == literal && inner(&p[1..], &v[1..]),
        }
    }
    fn skip_stars(p: &[char]) -> &[char] {
        let mut index = 0;
        while index < p.len() && p[index] == '*' {
            index += 1;
        }
        &p[index..]
    }
    let pattern: Vec<char> = pattern.chars().collect();
    let value: Vec<char> = value.chars().collect();
    inner(&pattern, &value)
}

/// 资源匹配：通配匹配，外加 shell 裸命令特例——`foo *` 同时匹配无参 `foo`
/// （尾随 ` *` 的 pattern 去掉后也按整体匹配一次）。
pub fn resource_matches(pattern: &str, value: &str) -> bool {
    let pattern = normalize_resource(pattern);
    let value = normalize_resource(value);
    if wildcard_match(&pattern, &value) {
        return true;
    }
    if let Some(bare) = pattern.strip_suffix(" *") {
        return wildcard_match(bare, &value);
    }
    false
}

/// 有序求值一组规则对一批 (action, resource) 的效果：
/// - 每个 resource 独立扫描全部规则，**最后一项匹配生效**；
/// - 跨 resource 合并：任一 deny → Deny；否则任一 ask → Ask；
///   否则**全部** resource 都被显式 allow 才 → Allow；否则 None。
/// - `action` 匹配：规则 action 为 `*` 或与调用 action 相等。
pub fn evaluate_rules(
    rules: &[PermissionRule],
    pairs: &[(String, String)],
) -> Option<PermissionEffect> {
    if pairs.is_empty() {
        return None;
    }
    let mut saw_deny = false;
    let mut saw_ask = false;
    let mut saw_unmatched = false;
    for (action, resource) in pairs {
        let mut matched: Option<PermissionEffect> = None;
        for rule in rules {
            if rule.action != "*" && !rule.action.eq_ignore_ascii_case(action) {
                continue;
            }
            if resource_matches(&rule.resource, resource) {
                matched = Some(rule.effect);
            }
        }
        match matched {
            Some(PermissionEffect::Deny) => saw_deny = true,
            Some(PermissionEffect::Ask) => saw_ask = true,
            Some(PermissionEffect::Allow) => {}
            None => saw_unmatched = true,
        }
    }
    if saw_deny {
        Some(PermissionEffect::Deny)
    } else if saw_ask {
        Some(PermissionEffect::Ask)
    } else if saw_unmatched {
        None
    } else {
        Some(PermissionEffect::Allow)
    }
}

/// 从 URL 提取 origin（`scheme://host[:port]`）；解析失败回退为原文。
fn url_origin(url: &str) -> String {
    let trimmed = url.trim();
    let Some(scheme_end) = trimmed.find("://") else {
        return trimmed.to_string();
    };
    let rest = &trimmed[scheme_end + 3..];
    let host_end = rest.find('/').unwrap_or(rest.len());
    trimmed[..scheme_end + 3 + host_end].to_string()
}

fn json_string<'a>(value: &'a serde_json::Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(|item| item.as_str()))
        .map(str::trim)
        .filter(|item| !item.is_empty())
}

/// 提取一次工具调用的 (action, resource) 列表。返回空向量表示该工具
/// 不参与规则求值（会话内部只读管理工具：update_plan/exit_plan_mode 等）。
///
/// - `run_command`：复合命令按 `command_policy::segments` 拆段，逐段各成
///   一个 resource——任一段 deny 即整令 deny（合并语义见 evaluate_rules）。
/// - `web_fetch`：resource 为 URL origin（与审批卡片粒度一致）。
/// - `mcp__*`：resource 即完整工具名，规则可写 `mcp__fs__*` 通配。
pub fn action_and_resources(tool: &str, arguments_json: &str) -> Vec<(String, String)> {
    let value: serde_json::Value =
        serde_json::from_str(arguments_json).unwrap_or_else(|_| serde_json::json!({}));
    let path = || {
        json_string(&value, &["path", "pattern", "directory"])
            .unwrap_or("*")
            .to_string()
    };
    match tool {
        "read_file" | "list_dir" | "glob_files" | "grep_files" | "repo_map" => {
            vec![("read".into(), path())]
        }
        "write_file" | "apply_patch" => vec![("edit".into(), path())],
        "save_memory" | "forget_memory" => vec![(
            "memory".into(),
            json_string(&value, &["name", "title"]).unwrap_or("*").to_string(),
        )],
        "run_command" => {
            let command = json_string(&value, &["command"]).unwrap_or_default();
            if command.is_empty() {
                return vec![("shell".into(), "*".into())];
            }
            let segments: Vec<String> = command_policy::split_segments(command)
                .into_iter()
                .map(|segment| segment.trim().to_string())
                .filter(|segment| !segment.is_empty())
                .collect();
            if segments.is_empty() {
                vec![("shell".into(), command.to_string())]
            } else {
                segments
                    .into_iter()
                    .map(|segment| ("shell".into(), segment))
                    .collect()
            }
        }
        "web_fetch" => vec![(
            "webfetch".into(),
            url_origin(json_string(&value, &["url"]).unwrap_or("*")),
        )],
        "web_search" => vec![(
            "websearch".into(),
            json_string(&value, &["query"]).unwrap_or("*").to_string(),
        )],
        _ if tool.starts_with("mcp__") => vec![("mcp".into(), tool.to_string())],
        "spawn_subagent" => vec![(
            "subagent".into(),
            json_string(&value, &["subagent_type", "type", "squad", "name"])
                .unwrap_or("*")
                .to_string(),
        )],
        "load_skill" => vec![(
            "skill".into(),
            json_string(&value, &["name", "skill"]).unwrap_or("*").to_string(),
        )],
        "ask_user" => vec![("question".into(), "*".into())],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(action: &str, resource: &str, effect: PermissionEffect) -> PermissionRule {
        PermissionRule {
            action: action.into(),
            resource: resource.into(),
            effect,
        }
    }

    fn pair(action: &str, resource: &str) -> (String, String) {
        (action.into(), resource.into())
    }

    #[test]
    fn wildcard_star_matches_across_separators_and_empty() {
        assert!(wildcard_match("src/*", "src/a/b/c.ts"));
        assert!(wildcard_match("src/*", "src/"));
        assert!(wildcard_match("*", "anything at all"));
        assert!(wildcard_match("git*push", "git push"));
        assert!(!wildcard_match("src/?", "src/ab"));
        assert!(wildcard_match("src/?", "src/a"));
        assert!(!wildcard_match("src", "src/a"));
        assert!(wildcard_match("src", "src"));
    }

    #[test]
    fn matching_is_case_insensitive_and_normalizes_slashes() {
        assert!(resource_matches("SRC/Generated/*", "src/generated/a.ts"));
        assert!(resource_matches("src/generated/*", "src\\generated\\a.ts"));
        assert!(resource_matches("./src/a.ts", "src/a.ts"));
    }

    #[test]
    fn shell_pattern_with_trailing_star_matches_bare_command() {
        assert!(resource_matches("git push *", "git push origin main"));
        assert!(resource_matches("git push *", "git push"));
        assert!(!resource_matches("git push *", "git pull"));
        assert!(resource_matches("npm", "npm"));
        assert!(!resource_matches("npm", "npm install"));
    }

    #[test]
    fn last_matching_rule_wins() {
        let rules = vec![
            rule("shell", "git *", PermissionEffect::Allow),
            rule("shell", "git push *", PermissionEffect::Deny),
        ];
        assert_eq!(
            evaluate_rules(&rules, &[pair("shell", "git push origin")]),
            Some(PermissionEffect::Deny)
        );
        assert_eq!(
            evaluate_rules(&rules, &[pair("shell", "git status")]),
            Some(PermissionEffect::Allow)
        );
        // 顺序颠倒后结果反转——有序语义。
        let reversed: Vec<_> = rules.into_iter().rev().collect();
        assert_eq!(
            evaluate_rules(&reversed, &[pair("shell", "git push origin")]),
            Some(PermissionEffect::Allow)
        );
    }

    #[test]
    fn unmatched_action_or_resource_yields_none() {
        let rules = vec![rule("shell", "git *", PermissionEffect::Allow)];
        assert_eq!(evaluate_rules(&rules, &[pair("edit", "src/a.ts")]), None);
        assert_eq!(evaluate_rules(&rules, &[pair("shell", "pnpm test")]), None);
        assert_eq!(evaluate_rules(&rules, &[]), None);
    }

    #[test]
    fn multi_resource_combines_deny_then_ask_then_requires_full_allow() {
        let allow_git = vec![rule("shell", "git *", PermissionEffect::Allow)];
        // 一段 allow、一段无规则 → 整体 None（部分覆盖不放行）。
        assert_eq!(
            evaluate_rules(
                &allow_git,
                &[pair("shell", "git status"), pair("shell", "rm -rf x")]
            ),
            None
        );
        // 全部显式 allow → Allow。
        assert_eq!(
            evaluate_rules(
                &allow_git,
                &[pair("shell", "git status"), pair("shell", "git diff")]
            ),
            Some(PermissionEffect::Allow)
        );
        // 任一 deny 即 Deny，即便其他段 allow。
        let with_deny = vec![
            rule("shell", "git *", PermissionEffect::Allow),
            rule("shell", "rm *", PermissionEffect::Deny),
        ];
        assert_eq!(
            evaluate_rules(
                &with_deny,
                &[pair("shell", "git status"), pair("shell", "rm -rf x")]
            ),
            Some(PermissionEffect::Deny)
        );
        // ask 优先于 allow、让位于 deny。
        let with_ask = vec![
            rule("shell", "git *", PermissionEffect::Allow),
            rule("shell", "rm *", PermissionEffect::Ask),
        ];
        assert_eq!(
            evaluate_rules(
                &with_ask,
                &[pair("shell", "git status"), pair("shell", "rm -rf x")]
            ),
            Some(PermissionEffect::Ask)
        );
    }

    #[test]
    fn wildcard_action_matches_every_action() {
        let rules = vec![rule("*", " secrets/* ", PermissionEffect::Deny)];
        assert_eq!(
            evaluate_rules(&rules, &[pair("read", "secrets/key.pem")]),
            Some(PermissionEffect::Deny)
        );
    }

    #[test]
    fn extraction_maps_tools_to_actions() {
        assert_eq!(
            action_and_resources("write_file", r#"{"path":"src/a.ts","content":"x"}"#),
            vec![pair("edit", "src/a.ts")]
        );
        assert_eq!(
            action_and_resources("read_file", r#"{"path":"src/a.ts"}"#),
            vec![pair("read", "src/a.ts")]
        );
        assert_eq!(
            action_and_resources("web_fetch", r#"{"url":"https://docs.rs/crate/tokio/1.0"}"#),
            vec![pair("webfetch", "https://docs.rs")]
        );
        assert_eq!(
            action_and_resources("web_search", r#"{"query":"rust async"}"#),
            vec![pair("websearch", "rust async")]
        );
        assert_eq!(
            action_and_resources("mcp__fs__write_file", r#"{"path":"a"}"#),
            vec![pair("mcp", "mcp__fs__write_file")]
        );
        assert_eq!(
            action_and_resources("ask_user", r#"{"questions":[]}"#),
            vec![pair("question", "*")]
        );
        // 会话内部管理工具不参与规则求值。
        assert!(action_and_resources("update_plan", r#"{"steps":[]}"#).is_empty());
        assert!(action_and_resources("exit_plan_mode", r"{}").is_empty());
    }

    #[test]
    fn compound_commands_split_into_per_segment_resources() {
        let pairs = action_and_resources("run_command", r#"{"command":"git status && del x"}"#);
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0], pair("shell", "git status"));
        assert_eq!(pairs[1], pair("shell", "del x"));
        // 单命令不拆分。
        let single = action_and_resources("run_command", r#"{"command":"cargo test"}"#);
        assert_eq!(single, vec![pair("shell", "cargo test")]);
    }

    #[test]
    fn permission_file_deserializes_documented_shape() {
        let file: PermissionFile = serde_json::from_str(
            r#"{"permissions":[
                {"action":"shell","resource":"git status *","effect":"allow"},
                {"action":"edit","resource":"src/generated/*","effect":"ask"},
                {"action":"webfetch","resource":"https://docs.rs/*","effect":"allow"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(file.permissions.len(), 3);
        assert_eq!(file.permissions[1].effect, PermissionEffect::Ask);
        // 缺省/空文件均合法。
        let empty: PermissionFile = serde_json::from_str("{}").unwrap();
        assert!(empty.permissions.is_empty());
    }
}
