/// 项目记忆查看器的只读 IPC 封装——写路径不在此（增删改经对话或文件系统）。
import { invoke } from '@tauri-apps/api/core';

export interface ProjectMemoryFile {
  name: string;
  entry: string;
  memoryType?: string | null;
  description: string;
  updatedAt: number;
  sizeBytes: number;
}

export interface ProjectMemoryWorkspace {
  id: string;
  label: string;
  files: ProjectMemoryFile[];
}

export const memoryApi = {
  listProjectMemories: () => invoke<ProjectMemoryWorkspace[]>('list_project_memories'),
  readMemoryFile: (workspaceId: string, name: string) =>
    invoke<string>('read_memory_file', { workspace_id: workspaceId, name }),
};
