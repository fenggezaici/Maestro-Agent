import { fireEvent, render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';

import AppsLauncher from './AppsLauncher';
import { fixtureConnector } from './appsFixture';

const props = () => ({
  onSelect: vi.fn(),
  onManage: vi.fn(),
  onConnect: vi.fn(),
});

describe('AppsLauncher', () => {
  it('lists connected apps with status and resource count', () => {
    render(<AppsLauncher connectors={[fixtureConnector]} {...props()} />);
    expect(screen.getByText('产品 Trello')).toBeInTheDocument();
    expect(screen.getByText(/已连接 · 1 个看板/)).toBeInTheDocument();
  });

  it('invokes select/manage/connect callbacks for the right connector', () => {
    const callbacks = props();
    render(<AppsLauncher connectors={[fixtureConnector]} {...callbacks} />);
    fireEvent.click(screen.getByText('产品 Trello'));
    expect(callbacks.onSelect).toHaveBeenCalledWith(fixtureConnector.id);
    fireEvent.click(screen.getByLabelText('管理 产品 Trello'));
    expect(callbacks.onManage).toHaveBeenCalledWith(fixtureConnector.id);
    fireEvent.click(screen.getByRole('button', { name: /连接应用/ }));
    expect(callbacks.onConnect).toHaveBeenCalledTimes(1);
  });

  it('shows an empty state when nothing is connected', () => {
    render(<AppsLauncher connectors={[]} {...props()} />);
    expect(screen.getByText('尚未连接应用')).toBeInTheDocument();
  });

  it('shows loading only when the list is empty', () => {
    render(<AppsLauncher connectors={[]} loading {...props()} />);
    expect(screen.getByText('正在读取连接…')).toBeInTheDocument();
  });

  it('marks error and disabled states distinctly', () => {
    const error = { ...fixtureConnector, id: 2, name: '故障 Trello', status: 'error' as const };
    const disabled = { ...fixtureConnector, id: 3, name: '停用 Trello', enabled: false };
    const { container } = render(<AppsLauncher connectors={[error, disabled]} {...props()} />);
    expect(container.querySelector('.connector-state-dot.error')).not.toBeNull();
    expect(container.querySelector('.connector-state-dot.disabled')).not.toBeNull();
    expect(screen.getByText(/连接异常/)).toBeInTheDocument();
    expect(screen.getByText(/已停用/)).toBeInTheDocument();
  });
});
