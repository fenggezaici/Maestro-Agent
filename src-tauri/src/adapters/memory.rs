//! 项目记忆磁盘层：`~/.maestro/memory/projects/<slug>-<hash16>/` 下的
//! MEMORY.md 索引 + 每事实一文件。索引由本模块**扫描重建**（非增量编辑）——
//! 用户手改/手删 topic 文件后索引依然自愈一致，这是与 ZCode 的关键差异
//! （ZCode 由模型手工维护索引行，可能腐烂）。
use std::{
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use sha2::{Digest, Sha256};

use crate::domain::{
    index_line, memory_body, parse_memory_file, render_memory_file, truncate_index,
    validate_memory_entry, validate_memory_name, AppResult, MemoryEntry, ProjectMemoryFileView,
    ProjectMemoryWorkspaceView, INDEX_FILE_NAME, MAX_MEMORIES_PER_PROJECT, WORKSPACE_META_NAME,
};

/// 记忆目录名的工作区 slug：目录名小写、非 `[a-z0-9._-]` 转 `-`、≤48 字符。
fn sanitize_slug(workspace_path: &Path) -> String {
    let base = workspace_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut slug = base
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(48)
        .collect::<String>();
    if slug.is_empty() {
        slug = "project".into();
    }
    slug
}

/// 工作区键的稳定哈希输入：能 canonicalize 用 canonical（解 symlink/8.3 短名），
/// 否则用原路径；统一 `\` → `/`，Windows 转小写——同一路径不因写法不同分叉。
fn normalized_key(workspace_path: &Path) -> String {
    let canonical =
        fs::canonicalize(workspace_path).unwrap_or_else(|_| workspace_path.to_path_buf());
    let mut text = canonical.to_string_lossy().replace('\\', "/");
    // Windows canonicalize 产出 `\\?\C:\...`  verbatim 前缀——去掉以保持键短且稳定。
    if let Some(stripped) = text.strip_prefix("//?/") {
        text = stripped.to_string();
    }
    if cfg!(windows) {
        text = text.to_lowercase();
    }
    text
}

/// `<slug>-<hash16>`：sha256(规范化路径) 前 16 位 hex——与 ZCode 同构。
pub fn project_dir_name(workspace_path: &Path) -> String {
    let hash = Sha256::digest(normalized_key(workspace_path).as_bytes())
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("{}-{}", sanitize_slug(workspace_path), hash)
}

pub fn memory_projects_root(maestro_dir: &Path) -> PathBuf {
    maestro_dir.join("memory").join("projects")
}

pub fn project_memory_dir(maestro_dir: &Path, workspace_path: &Path) -> PathBuf {
    memory_projects_root(maestro_dir).join(project_dir_name(workspace_path))
}

/// 确保项目记忆目录存在并写入 workspace 元数据（已有则不覆盖——路径可能因为
/// canonicalize 精度微微变化，保留首次记录更稳定）。失败即Err——调用方决定降级。
pub fn ensure_project_dir(maestro_dir: &Path, workspace_path: &Path) -> AppResult<PathBuf> {
    let dir = project_memory_dir(maestro_dir, workspace_path);
    fs::create_dir_all(&dir).map_err(|error| format!("无法创建记忆目录：{error}"))?;
    let meta = dir.join(WORKSPACE_META_NAME);
    if !meta.is_file() {
        fs::write(&meta, workspace_path.to_string_lossy().as_bytes())
            .map_err(|error| format!("无法写入记忆工作区元数据：{error}"))?;
    }
    Ok(dir)
}

struct ScannedFile {
    file_name: String,
    entry: String,
    description: String,
    memory_type: Option<crate::domain::MemoryType>,
    modified_secs: i64,
    len: u64,
}

/// 扫描目录顶层 `.md`（除 MEMORY.md 本身）——容错解析 frontmatter，
/// 按 mtime 倒序。索引重建与 manifest 共用此扫描，保证两者永远一致。
fn scan_memory_files(dir: &Path) -> Vec<ScannedFile> {
    let mut files = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return files;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if file_name == INDEX_FILE_NAME || !file_name.ends_with(".md") {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let (name, description, memory_type) = parse_memory_file(&content, &file_name);
        let meta = entry.metadata().ok();
        let modified_secs = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0);
        files.push(ScannedFile {
            file_name,
            entry: name,
            description,
            memory_type,
            modified_secs,
            len: meta.map(|m| m.len()).unwrap_or(0),
        });
    }
    files.sort_by(|a, b| {
        b.modified_secs
            .cmp(&a.modified_secs)
            .then_with(|| a.file_name.cmp(&b.file_name))
    });
    files
}

/// 扫描重建 MEMORY.md：mtime 倒序（新记忆在前），每条一行。
/// 重建是幂等全覆盖——索引永不为陈旧手工编辑所累。
pub fn regenerate_index(dir: &Path) -> AppResult<()> {
    let files = scan_memory_files(dir);
    let body = files
        .iter()
        .map(|file| index_line(&file.entry, &file.file_name, &file.description))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(dir.join(INDEX_FILE_NAME), format!("{body}\n"))
        .map_err(|error| format!("无法写入记忆索引：{error}"))
}

/// 读取注入用索引：不存在返回 None（该工作区还没有记忆）。
/// 内容截断到 200 行/25K 字符（domain::truncate_index）。
pub fn load_index(dir: &Path) -> Option<String> {
    let content = fs::read_to_string(dir.join(INDEX_FILE_NAME)).ok()?;
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(truncate_index(trimmed))
}

/// 写入一条记忆并重建索引。同名覆盖即更新语义。新建前校验数量上限——
/// 超限时模型须先 forget_memory 淘汰条目（索引容量约束显式化）。
pub fn save(dir: &Path, entry: &MemoryEntry) -> AppResult<()> {
    validate_memory_entry(entry)?;
    let target = dir.join(format!("{}.md", entry.name));
    if !target.is_file() {
        let count = scan_memory_files(dir).len();
        if count >= MAX_MEMORIES_PER_PROJECT {
            return Err(format!(
                "记忆已达 {MAX_MEMORIES_PER_PROJECT} 条上限：请先 forget_memory 淘汰过时条目，或更新同名记忆"
            ));
        }
    }
    fs::write(&target, render_memory_file(entry))
        .map_err(|error| format!("无法写入记忆文件：{error}"))?;
    regenerate_index(dir)
}

/// 删除一条记忆并重建索引；返回是否真的删到了文件。
pub fn forget(dir: &Path, name: &str) -> AppResult<bool> {
    let name = validate_memory_name(name)?;
    let target = dir.join(format!("{name}.md"));
    let existed = target.is_file();
    if existed {
        fs::remove_file(&target).map_err(|error| format!("无法删除记忆文件：{error}"))?;
    }
    regenerate_index(dir)?;
    Ok(existed)
}

/// 读取一条记忆的正文（frontmatter 已剥离——模型要的是内容不是元数据）。
pub fn read(dir: &Path, name: &str) -> AppResult<String> {
    let name = validate_memory_name(name)?;
    let target = dir.join(format!("{name}.md"));
    let content = fs::read_to_string(&target).map_err(|_| format!("记忆 {name} 不存在"))?;
    Ok(memory_body(&content))
}

/// list_memory 工具的模型向输出：每行 `name（type）— description · 更新时间`。
pub fn list_entries(dir: &Path) -> String {
    let files = scan_memory_files(dir);
    if files.is_empty() {
        return String::new();
    }
    files
        .iter()
        .map(|file| {
            let when = if file.modified_secs > 0 {
                chrono_free_datetime(file.modified_secs)
            } else {
                "未知时间".to_string()
            };
            let line = format!(
                "- {}（type: {}）— {}",
                file.entry,
                file.memory_type.map(|t| t.as_str()).unwrap_or("未标注"),
                if file.description.is_empty() {
                    "（无描述）"
                } else {
                    &file.description
                }
            );
            format!("{line} · {when}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 无 chrono 依赖的 epoch 秒 → `YYYY-MM-DD HH:MM` UTC 粗格式——清单展示够用，
/// 精确相对时间由前端查看器渲染。
fn chrono_free_datetime(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60
    )
}

/// Howard Hinnant 的 civil-from-days 算法（公历，纯整数）。
pub(crate) fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 456) / 153;
    let day = doy - (153 * mp - 457) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// manifest：抽取提示词里的「已有记忆清单」（含正文，供更新/去重判断）。
/// 总量超 `body_budget` 时降级为只列索引行——正文本身很小，预算按字节裁。
pub fn manifest(dir: &Path, body_budget: usize) -> String {
    let files = scan_memory_files(dir);
    if files.is_empty() {
        return "（空）".into();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for file in &files {
        let header = format!(
            "## {}（type: {}）\n{}\n",
            file.entry,
            file.memory_type.map(|t| t.as_str()).unwrap_or("未标注"),
            file.description
        );
        let path = dir.join(&file.file_name);
        let body = fs::read_to_string(&path)
            .map(|content| memory_body(&content))
            .unwrap_or_default();
        if used + body.len() <= body_budget {
            out.push_str(&header);
            out.push_str(&body);
            out.push_str("\n\n");
            used += body.len();
        } else {
            out.push_str(&header);
            out.push_str("（正文超出预算未嵌入）\n\n");
        }
    }
    out.trim().to_string()
}

/// 设置页查看器：扫描 memory/projects/* 全部项目目录。
pub fn list_workspaces(maestro_dir: &Path) -> Vec<ProjectMemoryWorkspaceView> {
    let root = memory_projects_root(maestro_dir);
    let mut workspaces = Vec::new();
    let Ok(entries) = fs::read_dir(&root) else {
        return workspaces;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        let label = fs::read_to_string(dir.join(WORKSPACE_META_NAME))
            .map(|path| path.trim().to_string())
            .ok()
            .filter(|path| !path.is_empty())
            .unwrap_or_else(|| id.clone());
        let mut files: Vec<ProjectMemoryFileView> = scan_memory_files(&dir)
            .into_iter()
            .map(|file| ProjectMemoryFileView {
                name: file.file_name,
                entry: file.entry,
                memory_type: file.memory_type.map(|t| t.as_str().to_string()),
                description: file.description,
                updated_at: file.modified_secs,
                size_bytes: file.len,
            })
            .collect();
        // 索引文件固定排最前（与 ZCode 查看器一致）；无内容时标注「未生成」由前端处理。
        if let Ok(meta) = fs::metadata(dir.join(INDEX_FILE_NAME)) {
            let updated_at = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs() as i64)
                .unwrap_or(0);
            files.insert(
                0,
                ProjectMemoryFileView {
                    name: INDEX_FILE_NAME.into(),
                    entry: INDEX_FILE_NAME.into(),
                    memory_type: None,
                    description: String::new(),
                    updated_at,
                    size_bytes: meta.len(),
                },
            );
        }
        workspaces.push(ProjectMemoryWorkspaceView { id, label, files });
    }
    workspaces.sort_by(|a, b| a.label.cmp(&b.label));
    workspaces
}

/// 查看器读取单个记忆文件内容（含索引）。`workspace_id` 与 `name` 都经严格
/// 校验——寻址只落在 memory/projects 内部，结构上没有逃逸面。
pub fn read_file_for_viewer(
    maestro_dir: &Path,
    workspace_id: &str,
    name: &str,
) -> AppResult<String> {
    // workspace_id 形如 `<slug>-<hash16>`：复用 slug 字符集白名单校验，拒绝 `..`/`/`。
    if workspace_id.is_empty()
        || workspace_id.len() > 80
        || !workspace_id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
    {
        return Err("无效的记忆工作区标识".into());
    }
    let valid_name = name == INDEX_FILE_NAME || validate_memory_name(name).is_ok();
    if !valid_name {
        return Err("无效的记忆文件名".into());
    }
    let file_name = if name == INDEX_FILE_NAME {
        INDEX_FILE_NAME.to_string()
    } else {
        format!("{}.md", validate_memory_name(name)?)
    };
    let path = memory_projects_root(maestro_dir)
        .join(workspace_id)
        .join(&file_name);
    // 前缀比较必须作用于 canonicalize 后的路径——`Path::starts_with` 是词法
    // 比较，`projects/../x.md` 词法上仍以 projects 开头却实际逃逸一级。
    // canonicalize 要求文件存在：不存在与「记忆文件不存在」同语义，正好合一。
    let root = memory_projects_root(maestro_dir);
    let canonical_root = fs::canonicalize(&root).map_err(|_| "记忆根目录不存在".to_string())?;
    let canonical = fs::canonicalize(&path).map_err(|_| "记忆文件不存在".to_string())?;
    if !canonical.starts_with(&canonical_root) {
        return Err("无效的记忆文件路径".into());
    }
    const MAX_VIEW_BYTES: usize = 32 * 1024;
    let content = fs::read_to_string(&canonical).map_err(|_| "记忆文件不存在".to_string())?;
    if content.len() > MAX_VIEW_BYTES {
        let mut cut = content.chars().take(MAX_VIEW_BYTES).collect::<String>();
        cut.push_str("\n…（预览截断）");
        Ok(cut)
    } else {
        Ok(content)
    }
}

/// 删除项目时连带清理其记忆目录（记忆归属项目生命周期）。目录不存在属正常。
pub fn remove_project(maestro_dir: &Path, workspace_path: &Path) -> AppResult<()> {
    let dir = project_memory_dir(maestro_dir, workspace_path);
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|error| format!("无法删除项目记忆目录：{error}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::MemoryType;

    fn sample_entry(name: &str) -> MemoryEntry {
        MemoryEntry {
            name: name.into(),
            memory_type: MemoryType::Feedback,
            description: format!("{name} 的一行描述"),
            body: format!("{name} 的正文内容"),
        }
    }

    #[test]
    fn dir_name_is_stable_slug_hash_and_windows_case_insensitive() {
        let path = Path::new(r"C:\Users\Dev\My Project");
        let name = project_dir_name(path);
        assert!(name.starts_with("my-project-"), "{name}");
        assert_eq!(name.len(), "my-project".len() + 1 + 16);
        // 同一路径大小写/斜杠写法不同 → 同一键（Windows）。
        if cfg!(windows) {
            let upper = Path::new(r"C:\USERS\DEV\MY PROJECT");
            assert_eq!(project_dir_name(path), project_dir_name(upper));
        }
        // 不同路径 → 不同键。
        assert_ne!(
            project_dir_name(path),
            project_dir_name(Path::new(r"C:\Users\Dev\Other"))
        );
    }

    #[test]
    fn slug_fallback_and_length_cap() {
        assert!(sanitize_slug(Path::new("")).len() <= 48);
        let long =
            Path::new("/very/long/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert!(sanitize_slug(long).len() <= 48);
    }

    #[test]
    fn save_then_index_regenerates_and_read_roundtrip() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("mem");
        fs::create_dir_all(&dir).unwrap();
        save(&dir, &sample_entry("alpha")).unwrap();
        save(&dir, &sample_entry("beta")).unwrap();
        let index = load_index(&dir).unwrap();
        assert!(
            index.contains("- [alpha](alpha.md) — alpha 的一行描述"),
            "{index}"
        );
        assert!(index.contains("- [beta](beta.md)"), "{index}");
        assert_eq!(read(&dir, "alpha").unwrap(), "alpha 的正文内容");
        // 同名覆盖 = 更新，不产生重复条目。
        save(&dir, &sample_entry("alpha")).unwrap();
        let index = load_index(&dir).unwrap();
        assert_eq!(index.matches("alpha.md").count(), 1);
    }

    #[test]
    fn hand_edited_topic_file_is_indexed_by_rebuild() {
        // 用户手改/手建 topic 文件（无 frontmatter）——扫描重建应编入裸条目。
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("mem");
        fs::create_dir_all(&dir).unwrap();
        save(&dir, &sample_entry("alpha")).unwrap();
        fs::write(dir.join("loose.md"), "手写的松散笔记").unwrap();
        regenerate_index(&dir).unwrap();
        let index = load_index(&dir).unwrap();
        assert!(index.contains("- [loose](loose.md)"), "{index}");
    }

    #[test]
    fn forget_removes_file_and_index_entry() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("mem");
        fs::create_dir_all(&dir).unwrap();
        save(&dir, &sample_entry("alpha")).unwrap();
        assert!(forget(&dir, "alpha").unwrap());
        assert!(!forget(&dir, "alpha").unwrap());
        assert!(load_index(&dir).is_none() || !load_index(&dir).unwrap().contains("alpha"));
    }

    #[test]
    fn save_enforces_count_cap_for_new_entries() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("mem");
        fs::create_dir_all(&dir).unwrap();
        for index in 0..MAX_MEMORIES_PER_PROJECT {
            save(&dir, &sample_entry(&format!("m{index:03}"))).unwrap();
        }
        assert!(save(&dir, &sample_entry("overflow")).is_err());
        // 覆盖已有条目不受上限影响。
        assert!(save(&dir, &sample_entry("m000")).is_ok());
    }

    #[test]
    fn viewer_listing_and_read_confined_to_memory_root() {
        let temp = tempfile::tempdir().unwrap();
        let maestro = temp.path().join("maestro");
        let workspace = temp.path().join("workspaces").join("demo-proj");
        fs::create_dir_all(&workspace).unwrap();
        let dir = ensure_project_dir(&maestro, &workspace).unwrap();
        save(&dir, &sample_entry("alpha")).unwrap();
        let list = list_workspaces(&maestro);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].label, workspace.to_string_lossy());
        assert_eq!(list[0].files[0].name, INDEX_FILE_NAME, "索引排最前");
        assert!(list[0].files.iter().any(|file| file.name == "alpha.md"));
        // 读取：索引与记忆条目可读；非法标识拒绝。
        let id = list[0].id.clone();
        assert!(read_file_for_viewer(&maestro, &id, "alpha")
            .unwrap()
            .contains("alpha 的正文内容"));
        assert!(read_file_for_viewer(&maestro, &id, INDEX_FILE_NAME).is_ok());
        assert!(read_file_for_viewer(&maestro, &id, "../escape").is_err());
        assert!(read_file_for_viewer(&maestro, "../..", "alpha").is_err());
        assert!(read_file_for_viewer(&maestro, &id, "UPPER").is_err());
        // 关键逃逸面：`..` 不含 `/`、能通过字符集校验，词法 starts_with 拦不住——
        // 在 projects 的上一级放置诱饵文件，证明即使逃逸目标真实存在也被拒绝。
        fs::write(maestro.join("memory").join("alpha.md"), "诱饵：上一级内容").unwrap();
        assert!(read_file_for_viewer(&maestro, "..", "alpha").is_err());
        assert!(read_file_for_viewer(&maestro, "..", INDEX_FILE_NAME).is_err());
    }

    #[test]
    fn remove_project_deletes_dir_and_tolerates_absence() {
        let temp = tempfile::tempdir().unwrap();
        let maestro = temp.path().join("maestro");
        let workspace = temp.path().join("proj");
        fs::create_dir_all(&workspace).unwrap();
        let dir = ensure_project_dir(&maestro, &workspace).unwrap();
        save(&dir, &sample_entry("alpha")).unwrap();
        remove_project(&maestro, &workspace).unwrap();
        assert!(!dir.exists());
        remove_project(&maestro, &workspace).unwrap();
    }

    #[test]
    fn manifest_embeds_bodies_within_budget_then_degrades() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("mem");
        fs::create_dir_all(&dir).unwrap();
        save(&dir, &sample_entry("alpha")).unwrap();
        save(&dir, &sample_entry("beta")).unwrap();
        let full = manifest(&dir, 8192);
        assert!(
            full.contains("alpha 的正文内容") && full.contains("beta 的正文内容"),
            "{full}"
        );
        let starved = manifest(&dir, 1);
        assert!(starved.contains("正文超出预算未嵌入"), "{starved}");
        assert_eq!(manifest(&dir.join("nonexistent"), 8192), "（空）");
    }
}
