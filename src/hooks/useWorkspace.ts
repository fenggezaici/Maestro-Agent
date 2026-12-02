/// Workspace hook: subscribes to the workspace store and triggers the
/// persisted-root load the first time the explorer/palette needs it.
import { useEffect } from 'react';

import {
  ensureWorkspaceLoaded, setWorkspaceMounted, useWorkspaceStore,
  type WorkspaceStore,
} from '../stores/useWorkspaceStore';

export function useWorkspaceLifecycle(enabled: boolean): void {
  useEffect(() => {
    setWorkspaceMounted(true);
    return () => useWorkspaceStore.getState().disconnect();
  }, []);
  useEffect(() => {
    if (enabled) ensureWorkspaceLoaded();
  }, [enabled]);
}

/** Reactive workspace state for panes that actually render it. Lifecycle stays
 * with the shell; a pane unmount must not wipe the shared workspace cache. */
export function useWorkspaceState(): WorkspaceStore {
  return useWorkspaceStore();
}

export function useWorkspace(enabled: boolean): WorkspaceStore {
  useWorkspaceLifecycle(enabled);
  return useWorkspaceState();
}

export type WorkspaceController = WorkspaceStore;
