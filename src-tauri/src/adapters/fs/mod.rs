//! Filesystem adapter: read-only, explicitly selected workspace browsing.
pub(crate) mod edit_match;
pub mod scoped;
pub mod workspace;

pub(crate) use scoped::walk_files as walk_source_files;
pub use scoped::{
    apply_patch, apply_patch_multi, glob_files, grep_files, is_sensitive_path, list_dir,
    read_binary_scoped, read_file, read_file_full, read_file_lines, remove_file, scoped_path,
    scoped_write_path, write_file, write_file_preserving_line_endings, WriteReport,
};
pub use workspace::{FileNode, WorkspaceInfo, WorkspaceService};
