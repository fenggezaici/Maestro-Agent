import { useCallback, useEffect, useState } from 'react';

import { connectorsApi, type ConnectorView, type TrelloBoardSummary } from '../api/connectors';
import { useKernelStore } from '../stores/useKernelStore';

function message(reason: unknown) {
  return reason instanceof Error ? reason.message : String(reason);
}

export function useConnectors(active: boolean) {
  const connectorsTick = useKernelStore((state) => state.connectorsTick);
  const connectorResourcesTick = useKernelStore((state) => state.connectorResourcesTick);
  const [connectors, setConnectors] = useState<ConnectorView[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [pending, setPending] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    if (!active) return;
    setLoading(true);
    try {
      setConnectors(await connectorsApi.list());
      setError(null);
    } catch (reason) {
      setError(message(reason));
    } finally {
      setLoading(false);
    }
  }, [active]);

  useEffect(() => { void refresh(); }, [refresh, connectorsTick]);

  const run = useCallback(async (key: string, action: () => Promise<unknown>) => {
    setPending(key);
    try {
      await action();
      await refresh();
      return null;
    } catch (reason) {
      return message(reason);
    } finally {
      setPending(null);
    }
  }, [refresh]);

  return {
    connectors,
    loading,
    error,
    pending,
    refresh,
    connectorResourcesTick,
    saveConnector: (input: { connectorId?: number | null; name: string; enabled: boolean; pollSeconds: number; apiKey: string; token: string }) =>
      run('save', () => connectorsApi.save(input)),
    deleteConnector: (id: number) => run(`delete-${id}`, () => connectorsApi.delete(id)),
    setEnabled: (id: number, enabled: boolean) => run(`enable-${id}`, () => connectorsApi.setEnabled(id, enabled)),
    syncNow: (id: number) => run(`sync-${id}`, () => connectorsApi.syncNow(id)),
    listTrelloBoards: (id: number) => connectorsApi.listTrelloBoards(id),
    setTrelloBoardSelection: (id: number, boards: TrelloBoardSummary[]) =>
      run(`boards-${id}`, () => connectorsApi.setTrelloBoardSelection(id, boards)),
    trelloBoardSnapshot: connectorsApi.trelloBoardSnapshot,
  };
}

export type ConnectorsController = ReturnType<typeof useConnectors>;
