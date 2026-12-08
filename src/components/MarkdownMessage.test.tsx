import { render, screen, fireEvent } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import MarkdownMessage, { OPEN_WORKSPACE_FILE_EVENT } from './MarkdownMessage';

function clickLinkAndCollect(name: string) {
  const events: string[] = [];
  const listener = (event: Event) => events.push((event as CustomEvent<string>).detail);
  window.addEventListener(OPEN_WORKSPACE_FILE_EVENT, listener);
  const link = screen.getByRole('link', { name });
  const prevented = !fireEvent.click(link);
  window.removeEventListener(OPEN_WORKSPACE_FILE_EVENT, listener);
  return { link, events, prevented };
}

describe('MarkdownMessage workspace file links', () => {
  it('dispatches open event for Windows absolute path links instead of navigating', () => {
    render(<MarkdownMessage content={'[review_config.py](D:/proj/core/review_config.py)'} light={false} />);
    const { link, events, prevented } = clickLinkAndCollect('review_config.py');
    // 回归核心：Windows 绝对路径曾被 defaultUrlTransform 剥成空 href——
    // 点击不 preventDefault，<a href="" target="_blank"> 真实导航重载整个 shell。
    expect(prevented).toBe(true);
    expect(events).toEqual(['D:/proj/core/review_config.py']);
    expect(link.getAttribute('href')).not.toBe('');
  });

  it('dispatches open event for backslash Windows paths', () => {
    render(<MarkdownMessage content={'[a.py](D:\\\\proj\\\\core\\\\a.py)'} light={false} />);
    const { events, prevented } = clickLinkAndCollect('a.py');
    expect(prevented).toBe(true);
    expect(events.length).toBe(1);
  });

  it('keeps relative workspace links working', () => {
    render(<MarkdownMessage content={'[main.ts](src/main.ts)'} light={false} />);
    const { events, prevented } = clickLinkAndCollect('main.ts');
    expect(prevented).toBe(true);
    expect(events).toEqual(['src/main.ts']);
  });

  it('strips dangerous javascript: links and never dispatches them as files', () => {
    render(<MarkdownMessage content={'[x](javascript:alert(1))'} light={false} />);
    const link = screen.queryByRole('link', { name: 'x' });
    if (link) {
      const events: string[] = [];
      const listener = (event: Event) => events.push((event as CustomEvent<string>).detail);
      window.addEventListener(OPEN_WORKSPACE_FILE_EVENT, listener);
      fireEvent.click(link);
      window.removeEventListener(OPEN_WORKSPACE_FILE_EVENT, listener);
      expect(events).toEqual([]);
      const href = link.getAttribute('href') ?? '';
      expect(href.startsWith('javascript:')).toBe(false);
    }
  });

  it('keeps external http links as external (no file dispatch)', () => {
    render(<MarkdownMessage content={'[site](https://example.com/page)'} light={false} />);
    const events: string[] = [];
    const listener = (event: Event) => events.push((event as CustomEvent<string>).detail);
    window.addEventListener(OPEN_WORKSPACE_FILE_EVENT, listener);
    fireEvent.click(screen.getByRole('link', { name: 'site' }));
    window.removeEventListener(OPEN_WORKSPACE_FILE_EVENT, listener);
    expect(events).toEqual([]);
  });
});
