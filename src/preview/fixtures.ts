import type { PlanCard, PlanStep, RunView, SessionBranch, SessionDetail, Snapshot } from '../api/types';
import type { ActivityDay, WorkbenchProject } from '../components/workspace';

const before = `#pragma once

#include <string>
#include "Bridge.h"

class BridgeSession {
public:
    explicit BridgeSession(Bridge* bridge)
        : bridge_(bridge) {}

    void start(const std::string& sessionId) {
        sessionId_ = sessionId;
        running_ = true;
        bridge_->open(sessionId_);
    }

    void stop() {
        bridge_->close(sessionId_);
        running_ = false;
    }

    bool isRunning() const { return running_; }

private:
    Bridge* bridge_;
    std::string sessionId_;
    bool running_ = false;
};
`;

const after = `#pragma once

#include <memory>
#include <mutex>
#include <string>
#include "Bridge.h"

class BridgeSession {
public:
    explicit BridgeSession(std::shared_ptr<Bridge> bridge)
        : bridge_(std::move(bridge)) {}

    void start(const std::string& sessionId) {
        std::scoped_lock lock(mutex_);
        if (running_) return;

        sessionId_ = sessionId;
        bridge_->open(sessionId_);
        running_ = true;
    }

    void stop() {
        std::scoped_lock lock(mutex_);
        if (!running_) return;

        bridge_->close(sessionId_);
        running_ = false;
        sessionId_.clear();
    }

    bool isRunning() const {
        std::scoped_lock lock(mutex_);
        return running_;
    }

private:
    std::shared_ptr<Bridge> bridge_;
    mutable std::mutex mutex_;
    std::string sessionId_;
    bool running_ = false;
};
`;

export const previewSettledPlan: PlanCard = {
  id: 203, sessionId: 101, runId: 1001, status: 'approved',
  draft: {
    title: 'Lifecycle hardening plan',
    summary: '已批准的静态计划示例：默认以紧凑摘要卡保留在时间线中。',
    steps: [
      '收敛 BridgeSession 所有权边界。',
      '让重复 start / stop 调用保持幂等。',
      '补齐并发生命周期回归测试。',
    ],
    diffs: [{ path: 'docs/lifecycle-hardening.md', before: '# Lifecycle\n', after: '# Lifecycle\n\nHardened ownership transitions.\n' }],
  },
};

export const previewPlan: PlanCard = {
  id: 204, sessionId: 102, runId: 1020, status: 'pending',
  draft: {
    title: 'Session lifecycle refactor',
    summary: '保留公共 API，分三步完善会话生命周期。静态示例。',
    steps: [
      '使用共享所有权管理 Bridge，避免悬空引用。',
      '让 start / stop 幂等，并保护并发状态转换。',
      '补充生命周期回归测试，再审查完整 Diff。',
    ],
    diffs: [
      { path: 'src/bridge/BridgeSession.h', before, after },
      { path: 'tests/BridgeSession.test.cpp', before: '#include "BridgeSession.h"\n\nTEST(BridgeSession, starts) {\n    EXPECT_TRUE(session.isRunning());\n}\n', after: '#include "BridgeSession.h"\n\nTEST(BridgeSession, stop_is_idempotent) {\n    session.start("test-session");\n    session.stop();\n    session.stop();\n    EXPECT_FALSE(session.isRunning());\n}\n\nTEST(BridgeSession, start_is_idempotent) {\n    session.start("test-session");\n    session.start("test-session");\n    EXPECT_EQ(bridge.openCount(), 1);\n}\n' },
    ],
  },
};

const mainOutput = '建议保留公共 API，收敛所有权与状态边界：start / stop 增加幂等保护，统一并发状态访问，再补生命周期回归测试。已按三步拆分任务（见右上任务计划面板），先从所有权收敛开始。改动集中在 [实现文件](D:/maestro_agent/src/bridge/BridgeSession.cpp) 内。';

const mainRun: RunView = {
  id: 1001, sessionId: 101, mode: 'code', status: 'completed', error: null,
  prompt: '重构 BridgeSession 的生命周期管理，保留现有 API。\n让重复 stop 安全，并修复并发状态切换问题，先提交修改计划。',
  output: mainOutput,
};

const mainTools = [
  { runId: 1001, tool: 'read_file', detail: 'src/bridge/BridgeSession.h', allowed: true, target: 'src/bridge/BridgeSession.h' },
  { runId: 1001, tool: 'write_file', detail: 'src/bridge/BridgeSession.cpp', allowed: true, target: 'src/bridge/BridgeSession.cpp' },
];

const mainParts = {
  1001: [
    { kind: 'reasoning' as const, text: '先梳理 BridgeSession 的所有权与状态切换边界。', startedAt: 0, endedAt: 2000 },
    { kind: 'tool' as const, index: 0, startedAt: 2000 },
    { kind: 'content' as const, text: '已定位生命周期边界，接下来检查调用方并实施最小修改。', startedAt: 3000 },
    { kind: 'tool' as const, index: 1, startedAt: 4000 },
    { kind: 'content' as const, text: mainOutput, startedAt: 5000 },
  ],
};

export const previewSnapshot: Snapshot = { ready: false, mode: 'plan', activeRuns: [], activeRun: null, lastRun: null, sequence: 0 };

/// Static task-tracker sample for the browser-only visual preview.
export const previewTaskPlan: PlanStep[] = [
  { id: '1', description: '梳理 BridgeSession 的现有调用方与状态边界', status: 'completed' },
  { id: '2', description: '重构所有权与并发访问，保留公共 API', status: 'in_progress' },
  { id: '3', description: '补充重复 stop 与并发切换的回归测试', status: 'pending' },
];

export interface PreviewProject extends Omit<WorkbenchProject, 'sessions'> { sessions: SessionDetail[] }

const levels = [0, 1, 2, 0, 1, 3, 1, 2, 2, 0, 4, 2, 1, 3, 0, 1, 2, 3, 2, 1, 0, 2, 3, 4, 2, 3, 1, 2, 1, 2, 4, 3, 2, 1, 3] as const;
const sampleActivity: ActivityDay[] = levels.map((level, index) => ({
  date: new Date(Date.UTC(2026, 9, 5) + index * 86400000).toISOString().slice(0, 10), level,
}));

function exampleSession(id: number, title: string, projectId: number): SessionDetail {
  return { session: { id, title, updatedAt: 1, runCount: 1, projectId, archived: false }, plans: [],
    runs: [{ ...mainRun, id: id * 10, sessionId: id, prompt: title, output: '此会话属于另一个预览项目。所有内容为本地 Mock，未连接 Rust 或模型服务。' }],
  };
}

export const previewProjects: PreviewProject[] = [
  { id: '1', name: 'Maestro-Agent', activity: sampleActivity, today: { changedLines: 120, completedPlans: 3 }, sessions: [
    { session: { id: 101, title: 'Refactor session lifecycle', updatedAt: 1, runCount: 1, projectId: 1, archived: false, activeBranchId: 201 }, runs: [mainRun], plans: [previewSettledPlan], tools: mainTools, parts: mainParts },
    { session: { id: 102, title: 'Improve event dispatch pipeline', updatedAt: 1, runCount: 1, projectId: 1, archived: false },
      runs: [{ ...mainRun, id: 1020, sessionId: 102, prompt: 'Improve event dispatch pipeline', output: '此会话属于另一个预览项目。所有内容为本地 Mock，未连接 Rust 或模型服务。' }],
      plans: [previewPlan] },
  ] },
  { id: '2', name: 'Agent Tools', activity: sampleActivity, today: { changedLines: 37, completedPlans: 1 }, sessions: [
    exampleSession(103, 'Review database migrations', 2), exampleSession(104, 'Add integration test coverage', 2),
  ] },
  { id: '3', name: 'Website', activity: sampleActivity, today: { changedLines: 0, completedPlans: 0 }, sessions: [
    exampleSession(105, 'Polish landing page', 3),
  ] },
];

export const previewBranches: SessionBranch[] = [
  { id: 201, sessionId: 101, name: 'main', parentBranchId: null, forkRunId: null, createdAt: 1, archived: false },
  { id: 202, sessionId: 101, name: '并发方案实验', parentBranchId: 201, forkRunId: 1001, createdAt: 2, archived: false, summary: '在这条路径上对比了三种并发模型的实现差异，验证了 tokio 选型，遗留压测未完成。', summaryThroughRunId: 1003 },
];

export const previewSessions = previewProjects.flatMap((project) => project.sessions.map((detail) => detail.session));

export function previewDetail(id: number | null, projects = previewProjects): SessionDetail | null {
  return projects.flatMap((project) => project.sessions).find((detail) => detail.session.id === id) ?? null;
}

