import { invoke } from '@tauri-apps/api/core';
import type { ChatMessage } from './types';

export interface ContextProjection {
  schemaVersion: number;
  systemSections: Array<{ name: string; content: string }>;
  messages: ChatMessage[];
  messageRefs: Array<{ role: string; bytes: number; truncated: boolean; runId: number | null; seq: number | null }>;
  compactionOperationId: string | null;
  replayedRunIds: number[];
  omittedRunIds: number[];
  systemHash: string;
  promptHash: string;
  toolsHash: string | null;
  estimatedTokens: number;
}

export const runContextProjectionApi = (runId: number) =>
  invoke<ContextProjection | null>('get_run_context_projection', { run_id: runId });
