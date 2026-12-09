/// Headless CLI 冒烟：与远端 test job 对齐——二进制真实启动、无 GUI 依赖、
/// 控制台子系统 attach 不崩溃的最低保证（tests/cli.rs 已覆盖 mock LLM 全链路）。
/// 刻意不经 shell：cmd 把命令位置的正斜杠当开关前缀，而 Windows 路径必须经过
/// 反斜杠转义层，任一环节出错都以难以诊断的方式失败。
import { execFileSync } from 'node:child_process';

const exe = process.platform === 'win32' ? 'target\\debug\\maestro.exe' : 'target/debug/maestro';

for (const args of [['--version'], ['doctor']]) {
  process.stdout.write(`$ ${exe} ${args.join(' ')}\n`);
  try {
    const out = execFileSync(exe, args, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
    process.stdout.write(out.trim().split('\n').slice(0, 3).join('\n') + '\n');
  } catch (error) {
    if (error.status == null) {
      console.error(`[smoke] 无法执行 ${exe}（${error.code ?? error.message}）——先跑 cargo build？`);
    } else {
      console.error(`[smoke] 退出码 ${error.status}：${exe} ${args.join(' ')}`);
    }
    process.exit(1);
  }
}
console.log('[smoke] headless CLI 冒烟通过');
