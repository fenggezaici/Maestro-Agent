/// Download the msedgedriver build that matches the installed WebView2 runtime.
/// tauri-driver refuses to start when the driver and runtime versions differ,
/// so this keeps `e2e-desktop.mjs` reproducible on a dev box and in CI.
import { execFileSync } from 'node:child_process';
import { createWriteStream } from 'node:fs';
import { mkdir, rm } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { pipeline } from 'node:stream/promises';

const root = fileURLToPath(new URL('../', import.meta.url));
const target = path.join(root, 'scripts', 'msedgedriver.exe');

function webview2Version() {
  const keys = [
    'HKLM\\SOFTWARE\\WOW6432Node\\Microsoft\\EdgeUpdate\\Clients\\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}',
    'HKCU\\SOFTWARE\\Microsoft\\EdgeUpdate\\Clients\\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}',
  ];
  for (const key of keys) {
    try {
      const out = execFileSync('reg', ['query', key, '/v', 'pv'], { encoding: 'utf8' });
      const match = /pv\s+REG_SZ\s+([\d.]+)/.exec(out);
      if (match) return match[1].trim();
    } catch { /* try the next hive */ }
  }
  throw new Error('WebView2 runtime not found (install the Evergreen runtime first)');
}

const version = webview2Version();
console.log(`WebView2 runtime: ${version}`);

const url = `https://msedgedriver.microsoft.com/${version}/edgedriver_win64.zip`;
const zip = path.join(root, 'scripts', 'msedgedriver.zip');
await mkdir(path.join(root, 'scripts'), { recursive: true });
const response = await fetch(url);
if (!response.ok) throw new Error(`download failed ${response.status}: ${url}`);
await pipeline(response.body, createWriteStream(zip));
// Expand-Archive 在部分 PowerShell/.NET 组合上会因 ExtractToDirectory 三参重载
// 解析失败而静默解压不全（CI 曾因此回退到 PATH 里版本不匹配的驱动），
// Windows 自带的 bsdtar 直接支持 zip，行为稳定且错误会以非零退出暴露。
await rm(target, { force: true });
// 必须用 Windows 系统自带的 bsdtar——PATH 里的 `tar` 在装有 Git Bash 的机器上
// 会解析成 GNU tar，而 GNU tar 不支持 zip，错误噪声离根因很远。
const bsdtar = path.join(process.env.SystemRoot ?? 'C:/Windows', 'System32', 'tar.exe');
execFileSync(bsdtar, ['-xf', 'msedgedriver.zip'], { stdio: 'inherit', cwd: path.join(root, 'scripts') });
await rm(zip, { force: true });
// 解压失败/驱动缺失时必须在这里爆炸——否则 tauri-driver 会静默捡到 PATH 里
// 版本不匹配的 msedgedriver，直到 session 创建才报出一个离根因很远的 500。
const probe = execFileSync(target, ['--version'], { encoding: 'utf8' });
const driverMajor = /MSEdgeDriver (\d+)/.exec(probe)?.[1];
if (driverMajor && driverMajor !== version.split('.')[0]) {
  throw new Error(`driver major ${driverMajor} does not match WebView2 runtime ${version}`);
}
console.log(`msedgedriver ready: ${probe.trim().split('\n')[0]}`);
