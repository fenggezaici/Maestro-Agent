//! 权限规则分层装载：全局 `~/.maestro/permissions.json` + 项目
//! `<workspace>/.maestro/permissions.json`（信任门控）按序合并求值。
//!
//! - 项目文件可入库共享，但**未信任的工作区不装载**（与 skills/agents/架构
//!   规则同一信任边界——克隆仓库不会自动获得授权）；
//! - 文件按 mtime 缓存，变更后下一次工具调用即生效；
//! - 解析失败的文件整体忽略并记录错误（可经 `file_status`  surfaced 到 UI），
//!   绝不静默应用半个文件，也绝不因坏文件拒绝服务。

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex as StdMutex,
    time::SystemTime,
};

use crate::domain::{
    evaluate_rules, PermissionEffect, PermissionFile, PermissionRule,
};

pub const PERMISSIONS_FILE_NAME: &str = "permissions.json";

struct CachedFile {
    mtime: Option<SystemTime>,
    len: u64,
    rules: Vec<PermissionRule>,
    error: Option<String>,
}

/// 单个权限文件的装载状态（UI 展示用）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionFileStatus {
    pub path: String,
    pub exists: bool,
    pub rule_count: usize,
    pub error: Option<String>,
    /// 项目文件且工作区未信任时为 true——文件存在但未生效。
    pub skipped_untrusted: bool,
}

pub struct Permissions {
    global_path: PathBuf,
    global: StdMutex<Option<CachedFile>>,
    /// 项目规则按 canonical 工作区根缓存；只有已信任的根才会入缓存。
    project: StdMutex<HashMap<PathBuf, CachedFile>>,
}

fn load_file(path: &Path) -> CachedFile {
    let meta = fs::metadata(path).ok();
    let (mtime, len) = meta
        .as_ref()
        .and_then(|m| m.modified().ok().map(|t| (Some(t), m.len())))
        .unwrap_or((None, 0));
    let (rules, error) = match fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<PermissionFile>(&text) {
            Ok(file) => (file.permissions, None),
            Err(reason) => (Vec::new(), Some(format!("权限文件解析失败：{reason}"))),
        },
        Err(_) => (Vec::new(), None),
    };
    CachedFile {
        mtime,
        len,
        rules,
        error,
    }
}

impl CachedFile {
    fn fresh(&self, path: &Path) -> bool {
        let Ok(meta) = fs::metadata(path) else {
            // 文件消失：缓存存在即过期（返回 false 触发重载，重载得到空规则）。
            return self.mtime.is_none() && self.rules.is_empty() && self.error.is_none();
        };
        let modified = meta.modified().ok();
        self.mtime == modified && self.len == meta.len()
    }
}

impl Permissions {
    pub fn new(maestro_dir: &Path) -> Self {
        Self {
            global_path: maestro_dir.join(PERMISSIONS_FILE_NAME),
            global: StdMutex::new(None),
            project: StdMutex::new(HashMap::new()),
        }
    }

    pub fn global_path(&self) -> &Path {
        &self.global_path
    }

    pub fn project_path(root: &Path) -> PathBuf {
        root.join(".maestro").join(PERMISSIONS_FILE_NAME)
    }

    fn global_rules(&self) -> Vec<PermissionRule> {
        {
            let cache = self.global.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = cache.as_ref() {
                if cached.fresh(&self.global_path) {
                    return cached.rules.clone();
                }
            }
        }
        let loaded = load_file(&self.global_path);
        let rules = loaded.rules.clone();
        *self.global.lock().unwrap_or_else(|e| e.into_inner()) = Some(loaded);
        rules
    }

    fn project_rules(&self, trusted_root: &Path) -> Vec<PermissionRule> {
        let canonical = trusted_root
            .canonicalize()
            .unwrap_or_else(|_| trusted_root.to_path_buf());
        let path = Self::project_path(trusted_root);
        {
            let cache = self.project.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = cache.get(&canonical) {
                if cached.fresh(&path) {
                    return cached.rules.clone();
                }
            }
        }
        let loaded = load_file(&path);
        let rules = loaded.rules.clone();
        self.project
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(canonical, loaded);
        rules
    }

    /// 合并后的有序规则：全局在前、项目在后（项目规则后匹配优先）。
    /// `trusted_root` 为 None 时只有全局层生效。
    pub fn rules_for(&self, trusted_root: Option<&Path>) -> Vec<PermissionRule> {
        let mut rules = self.global_rules();
        if let Some(root) = trusted_root {
            rules.extend(self.project_rules(root));
        }
        rules
    }

    /// 对一批 (action, resource) 求值；无命中返回 None。
    pub fn evaluate(
        &self,
        trusted_root: Option<&Path>,
        pairs: &[(String, String)],
    ) -> Option<PermissionEffect> {
        if pairs.is_empty() {
            return None;
        }
        evaluate_rules(&self.rules_for(trusted_root), pairs)
    }

    /// UI 状态：全局 + 指定工作区的文件装载情况。`project_root` 为资源管理器
    /// 当前根（未经信任过滤）——返回中会标注 skipped_untrusted。
    pub fn file_status(
        &self,
        project_root: Option<&Path>,
        project_trusted: bool,
    ) -> Vec<PermissionFileStatus> {
        let mut out = Vec::new();
        let global_exists = self.global_path.is_file();
        let global = load_file(&self.global_path);
        out.push(PermissionFileStatus {
            path: self.global_path.to_string_lossy().to_string(),
            exists: global_exists,
            rule_count: global.rules.len(),
            error: global.error,
            skipped_untrusted: false,
        });
        if let Some(root) = project_root {
            let path = Self::project_path(root);
            let exists = path.is_file();
            if project_trusted {
                let loaded = load_file(&path);
                out.push(PermissionFileStatus {
                    path: path.to_string_lossy().to_string(),
                    exists,
                    rule_count: loaded.rules.len(),
                    error: loaded.error,
                    skipped_untrusted: false,
                });
            } else {
                out.push(PermissionFileStatus {
                    path: path.to_string_lossy().to_string(),
                    exists,
                    rule_count: 0,
                    error: None,
                    skipped_untrusted: exists,
                });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::PermissionEffect;

    fn write(dir: &Path, content: &str) {
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        fs::write(dir, content).unwrap();
    }

    #[test]
    fn global_and_project_layers_merge_in_order() {
        let temp = std::env::temp_dir().join(format!("maestro-perm-{}", std::process::id()));
        let global_dir = temp.join("global");
        let project = temp.join("proj");
        write(
            &global_dir.join(PERMISSIONS_FILE_NAME),
            r#"{"permissions":[{"action":"shell","resource":"git *","effect":"allow"}]}"#,
        );
        write(
            &project.join(".maestro").join(PERMISSIONS_FILE_NAME),
            r#"{"permissions":[{"action":"shell","resource":"git push *","effect":"deny"}]}"#,
        );
        let permissions = Permissions::new(&global_dir);
        let rules = permissions.rules_for(Some(&project));
        assert_eq!(rules.len(), 2);
        // 项目规则在后 → 后匹配优先。
        assert_eq!(
            evaluate_rules(&rules, &[("shell".into(), "git push origin".into())]),
            Some(PermissionEffect::Deny)
        );
        assert_eq!(
            evaluate_rules(&rules, &[("shell".into(), "git status".into())]),
            Some(PermissionEffect::Allow)
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn broken_file_is_ignored_but_reported() {
        let temp = std::env::temp_dir().join(format!("maestro-perm-bad-{}", std::process::id()));
        write(&temp.join(PERMISSIONS_FILE_NAME), "{not json");
        let permissions = Permissions::new(&temp);
        assert!(permissions.rules_for(None).is_empty());
        let status = permissions.file_status(None, false);
        assert!(status[0].error.is_some());
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn untrusted_project_file_is_skipped_in_status() {
        let temp = std::env::temp_dir().join(format!("maestro-perm-trust-{}", std::process::id()));
        let project = temp.join("proj");
        write(
            &project.join(".maestro").join(PERMISSIONS_FILE_NAME),
            r#"{"permissions":[{"action":"shell","resource":"*","effect":"allow"}]}"#,
        );
        let permissions = Permissions::new(&temp);
        let status = permissions.file_status(Some(&project), false);
        assert_eq!(status.len(), 2);
        assert!(status[1].skipped_untrusted);
        assert_eq!(status[1].rule_count, 0);
        let _ = fs::remove_dir_all(&temp);
    }
}
