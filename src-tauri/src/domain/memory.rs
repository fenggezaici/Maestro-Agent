//! 项目记忆（Memory）领域契约：类型、校验与 frontmatter 序列化——纯数据无 IO。
//! 设计对齐 ZCode/Claude Code：`MEMORY.md` 索引 + 每条记忆一个 markdown 文件，
//! 类型分 user/feedback/project/reference 四种。与 ZCode 的差异：索引由 Rust
//! 扫描重建（adapters::memory），模型与提取器都不手工维护索引，杜绝索引腐烂。
use serde::{Deserialize, Serialize};

use crate::domain::AppResult;

pub const MAX_NAME_CHARS: usize = 64;
pub const MAX_DESCRIPTION_CHARS: usize = 200;
pub const MAX_BODY_BYTES: usize = 8192;
pub const MAX_MEMORIES_PER_PROJECT: usize = 200;
/// 索引注入上限：与 Claude Code/ZCode 一致（200 行或 25KB 先到为准）。
pub const INDEX_MAX_LINES: usize = 200;
pub const INDEX_MAX_CHARS: usize = 25_000;
pub const INDEX_FILE_NAME: &str = "MEMORY.md";
/// 记忆目录下的工作区元数据文件（一行原文绝对路径；非 .md，不进索引不注入）。
pub const WORKSPACE_META_NAME: &str = "workspace";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryType {
    /// 用户身份、专长与偏好。
    User,
    /// 用户对工作方式的纠正或确认（正文附原因）。
    Feedback,
    /// 代码与 git 历史看不出的项目目标、约束与进展。
    Project,
    /// 外部资源指针（wiki、issue tracker、看板等）。
    Reference,
}

impl MemoryType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Feedback => "feedback",
            Self::Project => "project",
            Self::Reference => "reference",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "user" => Some(Self::User),
            "feedback" => Some(Self::Feedback),
            "project" => Some(Self::Project),
            "reference" => Some(Self::Reference),
            _ => None,
        }
    }
}

/// 一条待写入的记忆（save_memory 工具与后台抽取共用的校验入口）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryEntry {
    pub name: String,
    pub memory_type: MemoryType,
    pub description: String,
    pub body: String,
}

/// kebab-case 记忆名：同时是文件名（`<name>.md`）与索引锚点——
/// 字符集收紧后路径逃逸在结构上不可能（无 `/`、`.`、`\`）。
pub fn validate_memory_name(name: &str) -> AppResult<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_NAME_CHARS
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        || trimmed.starts_with('-')
        || trimmed.ends_with('-')
        || trimmed.contains("--")
    {
        return Err("记忆名称必须为 1-64 位 kebab-case（小写字母、数字、单个连字符）".into());
    }
    Ok(trimmed)
}

pub fn validate_memory_entry(entry: &MemoryEntry) -> AppResult<()> {
    validate_memory_name(&entry.name)?;
    let description = entry.description.trim();
    if description.is_empty()
        || description.chars().count() > MAX_DESCRIPTION_CHARS
        || description.contains(['\n', '\r'])
    {
        return Err("记忆描述必须为 1-200 字符的单行文本".into());
    }
    if entry.body.trim().is_empty() || entry.body.len() > MAX_BODY_BYTES {
        return Err("记忆正文必须非空且不超过 8KB".into());
    }
    Ok(())
}

/// 序列化为带 YAML frontmatter 的 markdown——布局与 ZCode/Claude Code 一致，
/// 用户可直接阅读理解，也可用外部编辑器手改（索引重建时容错解析）。
pub fn render_memory_file(entry: &MemoryEntry) -> String {
    format!(
        "---\nname: {}\ndescription: {}\nmetadata:\n  type: {}\n---\n\n{}\n",
        entry.name,
        entry.description.trim(),
        entry.memory_type.as_str(),
        entry.body.trim()
    )
}

/// 从 markdown 容错解析 frontmatter 三元组——索引重建与 manifest 扫描用。
/// 用户手改的文件可能缺字段或格式松散：name 缺失时回退文件名（调用方传入），
/// type 缺失时为 None（索引行仍可生成，只是少了类型信息）。
pub fn parse_memory_file(
    content: &str,
    fallback_name: &str,
) -> (String, String, Option<MemoryType>) {
    let trimmed = content.trim_start_matches('\u{feff}');
    let mut name = fallback_name.trim_end_matches(".md").to_string();
    let mut description = String::new();
    let mut memory_type = None;
    if let Some(rest) = trimmed.strip_prefix("---") {
        if let Some(fence_end) = rest.find("\n---") {
            let frontmatter = &rest[..fence_end];
            let mut in_metadata = false;
            for line in frontmatter.lines() {
                let indentless = line.trim_start();
                if line.starts_with("metadata:") {
                    in_metadata = true;
                    continue;
                }
                if !line.starts_with(' ') && !line.starts_with('\t') {
                    in_metadata = false;
                }
                if let Some(value) = indentless.strip_prefix("name:") {
                    if !in_metadata {
                        name = value
                            .trim()
                            .trim_matches('"')
                            .trim_matches('\'')
                            .to_string();
                    }
                } else if let Some(value) = indentless.strip_prefix("description:") {
                    description = value
                        .trim()
                        .trim_matches('"')
                        .trim_matches('\'')
                        .to_string();
                } else if in_metadata {
                    if let Some(value) = indentless.strip_prefix("type:") {
                        memory_type =
                            MemoryType::parse(value.trim().trim_matches('"').trim_matches('\''));
                    }
                }
            }
        }
    }
    (name, description, memory_type)
}

/// 提取正文（frontmatter 之后的部分）；无 frontmatter 时返回全文——
/// read_memory 展示与抽取上下文嵌入用。
pub fn memory_body(content: &str) -> String {
    let trimmed = content.trim_start_matches('\u{feff}');
    if let Some(rest) = trimmed.strip_prefix("---") {
        if let Some(fence_end) = rest.find("\n---") {
            let mut body_start = 3 + fence_end + 4;
            if let Some(newline) = trimmed[body_start..].find('\n') {
                body_start += newline + 1;
            } else {
                body_start = trimmed.len();
            }
            return trimmed
                .get(body_start..)
                .unwrap_or_default()
                .trim()
                .to_string();
        }
    }
    trimmed.trim().to_string()
}

/// 索引行：`- [name](name.md) — description`（无描述时裸条目）。
pub fn index_line(name: &str, file_name: &str, description: &str) -> String {
    if description.trim().is_empty() {
        format!("- [{name}]({file_name})")
    } else {
        format!("- [{name}]({file_name}) — {}", description.trim())
    }
}

/// 索引注入截断：超 200 行或 25K 字符时截断并附警告（对齐 ZCode 行为）——
/// 提醒模型每条一行、细节进各自文件。
pub fn truncate_index(content: &str) -> String {
    let mut lines: Vec<&str> = content.lines().take(INDEX_MAX_LINES + 1).collect();
    let mut truncated = lines.len() > INDEX_MAX_LINES;
    lines.truncate(INDEX_MAX_LINES);
    let mut out = lines.join("\n");
    if out.chars().count() > INDEX_MAX_CHARS {
        out = out.chars().take(INDEX_MAX_CHARS).collect();
        truncated = true;
    }
    if truncated {
        out.push_str("\n[索引已截断：每条记忆保持一行（200 字符内），细节写入各自的记忆文件]");
    }
    out
}

// ---- IPC 视图（设置页记忆查看器） -------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectMemoryFileView {
    /// 文件名（`xxx.md`；索引文件在最前，名为 MEMORY.md）。
    pub name: String,
    /// 记忆条目名（frontmatter name 或文件名去后缀）。
    pub entry: String,
    pub memory_type: Option<String>,
    pub description: String,
    pub updated_at: i64,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectMemoryWorkspaceView {
    /// 目录名 `<slug>-<hash16>`——read_memory_file 的寻址键。
    pub id: String,
    /// workspace 元数据中的原始工作区路径；缺失时回退 slug。
    pub label: String,
    pub files: Vec<ProjectMemoryFileView>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> MemoryEntry {
        MemoryEntry {
            name: name.into(),
            memory_type: MemoryType::Project,
            description: "This project uses pnpm for all dependencies".into(),
            body: "所有依赖命令用 pnpm。**Why:** 避免多 lockfile。".into(),
        }
    }

    #[test]
    fn render_then_parse_roundtrips() {
        let rendered = render_memory_file(&entry("pnpm-only"));
        let (name, description, memory_type) = parse_memory_file(&rendered, "fallback");
        assert_eq!(name, "pnpm-only");
        assert_eq!(description, "This project uses pnpm for all dependencies");
        assert_eq!(memory_type, Some(MemoryType::Project));
        assert!(memory_body(&rendered).starts_with("所有依赖命令用 pnpm"));
    }

    #[test]
    fn parse_tolerates_missing_frontmatter_and_missing_type() {
        let (name, description, memory_type) =
            parse_memory_file("随手记的内容，没有 frontmatter", "loose-note.md");
        assert_eq!(name, "loose-note");
        assert!(description.is_empty());
        assert_eq!(memory_type, None);
        // 有 frontmatter 但缺 type。
        let partial = "---\nname: x\ndescription: 只有描述\n---\n\n正文";
        let (_, description, memory_type) = parse_memory_file(partial, "x.md");
        assert_eq!(description, "只有描述");
        assert_eq!(memory_type, None);
    }

    #[test]
    fn name_validation_rejects_path_traversal_and_bad_charset() {
        for bad in [
            "../escape",
            "a/b",
            "a\\b",
            "A-upper",
            "with space",
            "两点",
            "-lead",
            "tail-",
            "double--dash",
            "",
            "x".repeat(65).as_str(),
        ] {
            assert!(validate_memory_name(bad).is_err(), "{bad}");
        }
        for good in ["pnpm-only", "a", "x9", "0-1-2"] {
            assert!(validate_memory_name(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn entry_validation_enforces_single_line_description_and_body_cap() {
        let mut bad = entry("ok-name");
        bad.description = "多行\n描述".into();
        assert!(validate_memory_entry(&bad).is_err());
        let mut bad = entry("ok-name");
        bad.body = "x".repeat(MAX_BODY_BYTES + 1);
        assert!(validate_memory_entry(&bad).is_err());
        let mut bad = entry("ok-name");
        bad.body = "  ".into();
        assert!(validate_memory_entry(&bad).is_err());
        assert!(validate_memory_entry(&entry("ok-name")).is_ok());
    }

    #[test]
    fn index_truncation_caps_lines_and_chars() {
        let long_lines = (0..250)
            .map(|i| format!("- [m{i}](m{i}.md) — desc"))
            .collect::<Vec<_>>()
            .join("\n");
        let truncated = truncate_index(&long_lines);
        assert!(truncated.lines().count() <= INDEX_MAX_LINES + 1);
        assert!(truncated.contains("索引已截断"));
        let long_chars = "- [a](a.md) — ".to_string() + &"x".repeat(INDEX_MAX_CHARS + 100);
        assert!(truncate_index(&long_chars).contains("索引已截断"));
        let short = "- [a](a.md) — short";
        assert_eq!(truncate_index(short), short);
    }

    #[test]
    fn index_line_formats_bare_entry_without_description() {
        assert_eq!(index_line("a", "a.md", ""), "- [a](a.md)");
        assert_eq!(index_line("a", "a.md", "desc"), "- [a](a.md) — desc");
    }
}
