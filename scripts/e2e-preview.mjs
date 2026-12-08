/// Preview E2E: drives the built UI (`?preview=1`) in Chromium and asserts the
/// shell, composer, mode picker, slash panel and the splitter's keyboard
/// contract. Preview never calls IPC, so this covers layout/interaction only —
/// real backend flows live in `e2e-desktop.mjs`.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdir } from 'node:fs/promises';
import net from 'node:net';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';

const root = fileURLToPath(new URL('../', import.meta.url));
const output = path.join(root, 'artifacts', 'e2e');
const failures = [];

async function freePort(from, to) {
  for (let port = from; port < to; port++) {
    const listener = net.createServer();
    try {
      await new Promise((resolve, reject) => { listener.once('error', reject); listener.listen(port, '127.0.0.1', resolve); });
      await new Promise((resolve) => listener.close(resolve));
      return port;
    } catch (error) {
      if (error.code !== 'EADDRINUSE') throw error;
    }
  }
  throw new Error('no free port');
}

async function check(name, run) {
  try {
    await run();
    console.log(`  ok   ${name}`);
  } catch (error) {
    failures.push(`${name}: ${error.message}`);
    console.log(`  FAIL ${name}: ${error.message}`);
  }
}

function rgbChannels(color) {
  const match = color.match(/rgba?\(\s*([\d.]+)[,\s]+([\d.]+)[,\s]+([\d.]+)/);
  if (!match) throw new Error(`unsupported color: ${color}`);
  return match.slice(1, 4).map(Number);
}

function luminance(color) {
  const [r, g, b] = rgbChannels(color).map((value) => {
    const channel = value / 255;
    return channel <= 0.04045 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

function contrast(foreground, background) {
  const [high, low] = [luminance(foreground), luminance(background)].sort((a, b) => b - a);
  return (high + 0.05) / (low + 0.05);
}

const port = await freePort(1470, 1500);
const origin = `http://127.0.0.1:${port}`;
const server = spawn(process.execPath, [path.join(root, 'node_modules/vite/bin/vite.js'), 'preview', '--host', '127.0.0.1', '--port', String(port), '--strictPort'], { cwd: root, stdio: ['ignore', 'pipe', 'pipe'] });
let logs = '';
server.stdout.on('data', (data) => { logs = (logs + data).slice(-4000); });
server.stderr.on('data', (data) => { logs = (logs + data).slice(-4000); });

let browser;
try {
  const deadline = Date.now() + 30_000;
  while (true) {
    if (server.exitCode !== null) throw new Error(`preview server exited: ${logs}`);
    try { if ((await fetch(origin, { signal: AbortSignal.timeout(1000) })).ok) break; } catch { /* retry */ }
    if (Date.now() > deadline) throw new Error(`preview server timed out: ${logs}`);
    await new Promise((resolve) => setTimeout(resolve, 150));
  }

  await mkdir(output, { recursive: true });
  browser = await chromium.launch({ headless: true });
  const page = await browser.newPage({ viewport: { width: 1480, height: 920 }, reducedMotion: 'reduce' });
  const consoleErrors = [];
  page.on('pageerror', (error) => consoleErrors.push(error.message));
  await page.goto(`${origin}/?preview=1`, { waitUntil: 'networkidle' });

  await check('shell renders with the preview tag', async () => {
    await page.waitForSelector('.workbench', { timeout: 15_000 });
    assert.equal(await page.locator('.preview-tag').count(), 1);
  });

  await check('composer is present but disabled in preview (no IPC)', async () => {
    const input = page.getByLabel('发送消息');
    await input.waitFor({ timeout: 5_000 });
    assert.equal(await input.isDisabled(), true);
  });

  await check('composer image attachment opens its large preview from the thumbnail', async () => {
    const pixel = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==', 'base64');
    await page.locator('input[type="file"]').first().setInputFiles({ name: 'pixel.png', mimeType: 'image/png', buffer: pixel });
    const thumb = page.locator('.attachment-thumb').first();
    await thumb.waitFor({ timeout: 5_000 });
    const box = await thumb.boundingBox();
    assert.ok(box && box.width > 80 && box.height > 50, `thumbnail hit target too small: ${JSON.stringify(box)}`);
    await thumb.click();
    const viewer = page.locator('.attachment-viewer');
    await viewer.waitFor({ timeout: 5_000 });
    assert.ok((await viewer.locator('img').getAttribute('src'))?.startsWith('blob:'), 'expected the preview image to use the local object URL');
    await viewer.getByRole('button', { name: '关闭' }).click();
    await page.waitForSelector('.attachment-viewer', { state: 'detached', timeout: 5_000 });
  });

  await check('project rows use folder icons without losing collapse behavior', async () => {
    const toggle = page.locator('.project-toggle').first();
    await toggle.waitFor({ timeout: 5_000 });
    assert.equal(await toggle.locator('.project-folder-icon').count(), 1);
    assert.equal(await toggle.locator('.project-chevron').count(), 0);
    const beforeExpanded = await toggle.getAttribute('aria-expanded');
    await toggle.click();
    assert.notEqual(await toggle.getAttribute('aria-expanded'), beforeExpanded);
    await toggle.click();
    assert.equal(await toggle.getAttribute('aria-expanded'), beforeExpanded);
  });

  await check('delivery squad template exposes staged gated members in the sandbox', async () => {
    await page.locator('.primary-navigation > button.navigation-item').nth(3).click();
    await page.locator('.sandbox-root').waitFor({ timeout: 10_000 });
    await page.getByRole('button', { name: /预置模板/ }).click();
    await page.getByRole('button', { name: /示例：交付军团/ }).click();
    const squadNode = page.locator('.react-flow__node', { hasText: 'delivery-team' }).first();
    await squadNode.waitFor({ timeout: 5_000 });
    await squadNode.dblclick();
    await page.locator('.react-flow__node', { hasText: 'coder' }).first().waitFor({ timeout: 5_000 });
    await page.locator('.react-flow__node', { hasText: '阶段 1' }).first().waitFor({ timeout: 5_000 });
    await page.locator('.react-flow__node', { hasText: '阶段 2 · 门禁' }).first().waitFor({ timeout: 5_000 });
    await page.locator('.react-flow__node', { hasText: '阶段 3 · 门禁' }).first().waitFor({ timeout: 5_000 });
    await page.getByRole('button', { name: /校验/ }).click();
    await page.locator('.sandbox-status').waitFor({ timeout: 5_000 });
    assert.equal(await page.locator('.issue-error').count(), 0);
    await page.locator('.primary-navigation > button.navigation-item').nth(0).click();
  });

  await check('mode picker lists every mode', async () => {
    await page.getByLabel('由 Rust 强制执行').click();
    for (const label of ['计划', '代码', '确认', '自动']) {
      await page.getByText(label, { exact: true }).first().waitFor({ timeout: 5_000 });
    }
    await page.keyboard.press('Escape');
  });

  await check('sidebar splitter is keyboard operable', async () => {
    const separator = page.getByRole('separator', { name: '调整侧栏宽度' });
    const before = Number(await separator.getAttribute('aria-valuenow'));
    await separator.focus();
    await page.keyboard.press('ArrowRight');
    const after = Number(await separator.getAttribute('aria-valuenow'));
    assert.ok(after > before, `expected ${after} > ${before}`);
    await page.keyboard.press('Home');
    assert.equal(Number(await separator.getAttribute('aria-valuenow')), 220);
  });

  await check('project editor dialog renames a project', async () => {
    const row = page.locator('.project-row').first();
    const name = (await row.locator('.project-name').textContent()).trim();
    await row.getByLabel(new RegExp(`项目 .* 操作`)).click();
    await page.getByText('编辑项目', { exact: true }).click();
    const input = page.getByLabel('项目名称');
    await input.waitFor({ timeout: 5_000 });
    assert.equal(await input.inputValue(), name);
    await input.fill(`${name}-改`);
    await page.getByRole('button', { name: '保存' }).click();
    await page.locator('.project-name', { hasText: `${name}-改` }).first().waitFor({ timeout: 5_000 });
  });

  await check('completed execution folds into one ruled summary and leaves the final answer visible', async () => {
    const summaries = page.locator('.execution-summary');
    assert.equal(await summaries.count(), 1);
    const summary = summaries.first();
    assert.equal(await summary.getAttribute('aria-expanded'), 'false');
    assert.equal(await page.getByText('已定位生命周期边界，接下来检查调用方并实施最小修改。').count(), 0);
    await page.getByText(/建议保留公共 API/).waitFor({ timeout: 5_000 });
    const rule = await summary.evaluate((element) => getComputedStyle(element).borderBottomWidth);
    assert.equal(rule, '1px');
    await summary.click();
    await page.getByText('已定位生命周期边界，接下来检查调用方并实施最小修改。').waitFor({ timeout: 5_000 });
    await summary.click();
    assert.equal(await summary.getAttribute('aria-expanded'), 'false');
    await page.screenshot({ path: path.join(output, 'preview-execution-fold.png'), fullPage: false });
  });

  await check('branch tree is readable in preview without fake switching', async () => {
    const trigger = page.getByRole('button', { name: '切换会话分支' });
    await trigger.waitFor({ timeout: 5_000 });
    await trigger.click();
    await page.getByRole('menu', { name: '会话分支列表' }).waitFor({ timeout: 5_000 });
    await page.getByText('并发方案实验').waitFor({ timeout: 5_000 });
    await page.getByText('从 #1001 分叉').waitFor({ timeout: 5_000 });
    assert.equal(await page.getByRole('menuitemradio', { name: /并发方案实验/ }).isDisabled(), true);
    await page.keyboard.press('Escape');
  });

  await check('settled plan stays as a compact summary and expands full text on demand', async () => {
    const card = page.locator('[aria-label="计划审批 203"]');
    await card.getByRole('button', { name: '查看全文' }).waitFor({ timeout: 5_000 });
    await card.getByText('3 步 · 1 个文件').waitFor({ timeout: 5_000 });
    assert.equal(await card.getByText('补齐并发生命周期回归测试。').count(), 0);
    assert.equal(await card.getByRole('button', { name: '实施计划' }).count(), 0);
    await page.screenshot({ path: path.join(output, 'preview-plan-summary.png'), fullPage: false });
    await card.getByRole('button', { name: '查看全文' }).click();
    await card.getByText('补齐并发生命周期回归测试。').waitFor({ timeout: 5_000 });
    await card.getByRole('button', { name: /审查 Diff/ }).waitFor({ timeout: 5_000 });
    await card.getByRole('button', { name: /折叠计划 Lifecycle hardening plan/ }).click();
    assert.equal(await card.getByText('补齐并发生命周期回归测试。').count(), 0);
  });

  await check('change scope defaults to latest turn and switches to cumulative', async () => {
    await page.getByRole('button', { name: '切换右侧面板' }).click();
    await page.getByRole('button', { name: 'src/bridge/BridgeSession.cpp' }).waitFor({ timeout: 5_000 });
    assert.equal(await page.getByRole('button', { name: 'docs/earlier-turn.md' }).count(), 0);
    await page.getByRole('button', { name: '会话累计' }).click();
    await page.getByRole('button', { name: 'docs/earlier-turn.md' }).waitFor({ timeout: 5_000 });
    await page.getByRole('button', { name: '最新一轮' }).click();
    assert.equal(await page.getByRole('button', { name: 'docs/earlier-turn.md' }).count(), 0);
  });

  await check('per-turn change summary remains embedded and expands details', async () => {
    const card = page.getByRole('button', { name: /2 个文件已更改/ }).first();
    await card.waitFor({ timeout: 5_000 });
    assert.equal(await card.evaluate((element) => element.closest('[data-turn-id]')?.getAttribute('data-turn-id')), '1001');
    assert.equal(await card.getAttribute('aria-expanded'), 'false');
    await card.click();
    const turns = page.getByRole('region', { name: '对话轮次' });
    await turns.getByText('BridgeSession.cpp').first().waitFor({ timeout: 5_000 });
    await turns.getByText('BridgeSession.test.cpp').first().waitFor({ timeout: 5_000 });
    await turns.getByRole('button', { name: '审查' }).first().click();
    await page.locator('[aria-label="Diff src/bridge/BridgeSession.cpp"]').waitFor({ timeout: 5_000 });
  });

  await check('plan card exposes implement and revise actions in preview', async () => {
    await page.getByRole('button', { name: /Improve event dispatch/ }).click();
    const implement = page.getByRole('button', { name: '实施计划' });
    const revise = page.getByRole('button', { name: '修改计划' });
    await implement.waitFor({ timeout: 5_000 });
    await revise.waitFor({ timeout: 5_000 });
    assert.equal(await implement.isDisabled(), true);
    assert.equal(await revise.isDisabled(), true);
    await page.getByText('静态预览：按钮仅供展示，不执行或应用修改。').waitFor({ timeout: 5_000 });
  });

  await check('light theme thought label and readable conversation contrast', async () => {
    const lightPage = await browser.newPage({ viewport: { width: 1480, height: 920 }, reducedMotion: 'reduce' });
    await lightPage.addInitScript(() => {
      localStorage.setItem('maestro.ui.v1.preview', JSON.stringify({ theme: 'light', provider: 'openai', previewModel: 'gpt-5.2' }));
    });
    await lightPage.goto(`${origin}/?preview=1`, { waitUntil: 'networkidle' });
    await lightPage.waitForSelector('.workbench', { timeout: 15_000 });
    const trigger = lightPage.getByLabel('选择模型');
    await trigger.waitFor({ timeout: 5_000 });
    assert.match((await trigger.textContent()) ?? '', /中/);
    const inputColors = await lightPage.getByLabel('发送消息').evaluate((element) => {
      const shell = element.closest('.composer');
      return {
        text: getComputedStyle(element).color,
        placeholder: getComputedStyle(element, '::placeholder').color,
        surface: getComputedStyle(shell).backgroundColor,
      };
    });
    assert.ok(contrast(inputColors.text, inputColors.surface) >= 12, `input text contrast too low: ${inputColors.text} on ${inputColors.surface}`);
    assert.ok(contrast(inputColors.placeholder, inputColors.surface) >= 4.5, `placeholder contrast too low: ${inputColors.placeholder} on ${inputColors.surface}`);
    const copyColors = await lightPage.locator('.agent-copy').first().evaluate((element) => {
      const pane = element.closest('.conversation-pane');
      return { text: getComputedStyle(element).color, surface: getComputedStyle(pane).backgroundColor };
    });
    assert.ok(contrast(copyColors.text, copyColors.surface) >= 12, `chat text contrast too low: ${copyColors.text} on ${copyColors.surface}`);
    const secondaryColors = await lightPage.locator('.task-plan-current').first().evaluate((element) => {
      const card = element.closest('.task-plan-panel');
      return { text: getComputedStyle(element).color, surface: getComputedStyle(card).backgroundColor };
    });
    assert.ok(contrast(secondaryColors.text, secondaryColors.surface) >= 7, `secondary chat text contrast too low: ${secondaryColors.text} on ${secondaryColors.surface}`);
    await lightPage.screenshot({ path: path.join(output, 'preview-shell-light.png'), fullPage: false });
    await lightPage.close();
  });

  await check('workspace file link in markdown never navigates the shell', async () => {
    // 回归：Windows 绝对路径链接曾被剥成空 href，点击不再 preventDefault——
    // <a href="" target="_blank"> 真实导航到当前页 URL，整个应用 shell 重载。
    // 放在最后：点击会真实触发应用内打开文件（右侧面板切到 explorer），
    // 这是预期的端到端行为但会改变面板状态，不能影响前面的用例。
    // reload 归零前面的导航/面板状态，保证链接锚点稳定可见。
    await page.reload({ waitUntil: 'networkidle' });
    const link = page.locator('.markdown-message a.workspace-file-link').first();
    await link.waitFor({ state: 'attached', timeout: 5_000 });
    assert.ok((await link.getAttribute('href')) !== '', 'windows-absolute file link href stripped empty');
    let popups = 0;
    page.on('popup', () => { popups += 1; });
    const before = page.url();
    await link.dispatchEvent('click');
    await page.locator('.preview-toolbar-path', { hasText: 'BridgeSession.cpp' }).waitFor({ timeout: 5_000 });
    assert.equal(page.url(), before, 'clicking a workspace file link navigated the shell');
    assert.equal(popups, 0, 'clicking a workspace file link opened a popup');
  });

  await check('no uncaught page errors', async () => {
    assert.deepEqual(consoleErrors, []);
  });

  await page.screenshot({ path: path.join(output, 'preview-shell.png'), fullPage: false });
} finally {
  await browser?.close();
  server.kill();
}

if (failures.length) {
  console.error(`\n${failures.length} preview E2E check(s) failed`);
  process.exit(1);
}
console.log('\npreview E2E passed');
