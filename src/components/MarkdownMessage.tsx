import { Children, memo, useMemo, useState, type ReactElement, type ReactNode } from 'react';
import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';
import { Light as SyntaxHighlighter } from 'react-syntax-highlighter';
import { atomOneDark, atomOneLight } from 'react-syntax-highlighter/dist/esm/styles/hljs';
import javascript from 'react-syntax-highlighter/dist/esm/languages/hljs/javascript';
import typescript from 'react-syntax-highlighter/dist/esm/languages/hljs/typescript';
import python from 'react-syntax-highlighter/dist/esm/languages/hljs/python';
import cpp from 'react-syntax-highlighter/dist/esm/languages/hljs/cpp';
import bash from 'react-syntax-highlighter/dist/esm/languages/hljs/bash';
import json from 'react-syntax-highlighter/dist/esm/languages/hljs/json';
import { Check, Copy } from 'lucide-react';

export const OPEN_WORKSPACE_FILE_EVENT = 'maestro:open-workspace-file';

/// Windows 绝对路径判定：反斜杠经 markdown URL 编码后以 %5C 形态到达，
/// 三种分隔形态（/、\、%5C）都要认。
function isWindowsAbsolutePath(href: string): boolean {
  if (!/^[A-Za-z]:/.test(href)) return false;
  const rest = href.slice(2);
  return rest.startsWith('/') || rest.startsWith(String.fromCharCode(92)) || rest.toLowerCase().startsWith('%5c');
}

function workspaceFileHref(href: string | undefined): string | null {
  if (!href || href.startsWith('#') || href.startsWith('//')) return null;
  if (!isWindowsAbsolutePath(href) && /^[a-z][a-z0-9+.-]*:/i.test(href)) return null;
  const path = href.split('#')[0].split('?')[0];
  if (!path) return null;
  try { return decodeURIComponent(path); } catch { return path; }
}

/// react-markdown 的 defaultUrlTransform 把 `D:/…` 当成未知协议剥成空串——
/// 空 href 的锚点点击时不再 preventDefault，`<a href="" target="_blank">`
/// 真实导航到当前页 URL，在 Tauri 下重载整个应用 shell（用户实测：
/// 窗口消失再出现、文件读取状态清空、时间线重建错乱）。
/// 这里自定义 transform：放行工作区文件路径（相对 + Windows 绝对），
/// 保留 http(s)/mailto 外链，继续剥离 javascript:/data: 等危险 scheme。
function urlTransform(href: string): string {
  if (!href) return href;
  if (isWindowsAbsolutePath(href)) return href;
  const scheme = /^([a-z][a-z0-9+.-]*):/i.exec(href)?.[1]?.toLowerCase();
  if (!scheme) return href; // 相对路径 / 片段 / 查询，原样放行
  if (scheme === 'http' || scheme === 'https' || scheme === 'mailto') return href;
  return ''; // 危险或未知协议仍然剥除，XSS 防线不失守
}

for (const [name, grammar] of Object.entries({ javascript, typescript, python, cpp, bash, json })) SyntaxHighlighter.registerLanguage(name, grammar);

/// Stable plugin list: a fresh array would re-parse every message on each render.
const REMARK_PLUGINS = [remarkGfm];

function CodeBlock({ code, language, light }: { code: string; language: string; light: boolean }) {
  const [copied, setCopied] = useState(false);
  const [failed, setFailed] = useState(false);
  const aliases: Record<string, string> = { js: 'javascript', ts: 'typescript', sh: 'bash', 'c++': 'cpp' };
  const name = aliases[language] ?? language;
  return <div className="message-code-block"><header><span>{language || 'text'}</span><button type="button" aria-label="复制代码" onClick={async () => {
    try { await navigator.clipboard.writeText(code); setCopied(true); setFailed(false); } catch { setFailed(true); }
  }}>{copied ? <Check size={12} /> : <Copy size={12} />}{copied ? 'Copied' : 'Copy'}</button></header>
    <SyntaxHighlighter language={['javascript', 'typescript', 'python', 'cpp', 'bash', 'json'].includes(name) ? name : 'text'} style={light ? atomOneLight : atomOneDark} customStyle={{ margin: 0, background: 'transparent', fontFamily: 'var(--code-font)', fontSize: 'var(--code-size)' }} wrapLongLines={false}>{code}</SyntaxHighlighter>
    {failed && <span className="clipboard-error">无法访问剪贴板，请手动复制。</span>}
  </div>;
}

function MarkdownMessage({ content, light }: { content: string; light: boolean }) {
  // Component types must keep their identity: a fresh object here makes React
  // unmount and rebuild every code block (and re-run highlighting) on render.
  const components = useMemo(() => ({
    img: ({ alt }: { alt?: string }) => <span className="blocked-remote-media">[远程图片未加载：{alt || 'image'}]</span>,
    a: ({ children, href }: { children?: ReactNode; href?: string }) => {
      const file = workspaceFileHref(href);
      if (!file) {
        // 外部 http(s)/mailto 链接保持原样；危险 scheme 已被 transform 剥除，
        // 无 href 的锚点天然不可导航。
        return <a href={href} target="_blank" rel="noopener noreferrer">{children}</a>;
      }
      // 文件引用永不交给浏览器默认行为：preventDefault 无条件先行。
      // WebView2 一次真实导航就足以重载整个应用 shell。
      return <a href={href} target="_blank" rel="noopener noreferrer" className="workspace-file-link" onClick={(event) => {
        event.preventDefault();
        window.dispatchEvent(new CustomEvent(OPEN_WORKSPACE_FILE_EVENT, { detail: file }));
      }}>{children}</a>;
    },
    pre: ({ children }: { children?: ReactNode }) => {
      const child = Children.only(children) as ReactElement<{ className?: string; children?: ReactNode }>;
      const language = /language-([\w+-]+)/.exec(child.props.className ?? '')?.[1] ?? '';
      return <CodeBlock code={String(child.props.children ?? '').replace(/\n$/, '')} language={language} light={light} />;
    },
  }), [light]);
  return <div className="markdown-message"><ReactMarkdown skipHtml remarkPlugins={REMARK_PLUGINS} urlTransform={urlTransform} components={components}>{content}</ReactMarkdown></div>;
}

/// Streaming re-renders the timeline on every token; only the growing message
/// should re-parse, so unchanged history skips markdown + highlighting.
export default memo(MarkdownMessage);
