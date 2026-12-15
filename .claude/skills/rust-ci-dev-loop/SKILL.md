---
name: rust-ci-dev-loop
description: 自动化执行 Rust"本地开发与预检 -> GitHub Actions 云端构建 -> 拉取产物本地运行测试 -> 日志分析与迭代修复"的闭环工作流。当用户要求初始化该流程、推送代码并验证云端 Release 产物、或自主迭代修复运行期问题时触发。
---

# Rust Cloud-Build & Local-Test Dev Loop Skill

你现在具备执行 **Rust 云端构建 + 本地测试分析闭环** 的智能体能力。请严格遵循以下状态机与安全红线，禁止跳过门禁步骤。

## 触发模式判断
1. **初始化模式（Bootstrap）**：如果当前项目缺少 `.github/workflows/build-loop.yml` 或 `Cargo.toml` 中缺少 `[profile.dev-release]`，先参考 `templates/build-loop.yml` 与用户确认目标平台后完成脚手架搭建。
2. **迭代闭环模式（Iteration Loop）**：项目流水线已就绪，执行下面的标准 5 步循环推进任务。

---

## 核心安全红线 (Hard Guardrails)
- **分支隔离**：严禁向 `main` 或 `master` 分支直接推送未验证的循环提交；若当前处于主分支，必须先提示或切出 `dev` / `agent/<task>` 分支。
- **本地门禁**：在 `loop_driver.sh precheck` 未返回退出码 0 之前，**严禁执行 `git push`**。
- **循环熔断**：单次用户指令下，最多自主执行 **3 轮** 完整云端构建循环。超过 3 轮仍未解决，必须暂停并输出诊断报告，交由人类决策。
- **日志纪律**：禁止一次性读取超过 500 行的原始运行日志；优先读取脚本输出的结构化摘要，再针对关键词（如 `PANIC`、`ERROR`）精准检索全量日志。

---

## 标准执行状态机 (Execution Workflow)

在开始循环前，先读取或创建 `.agent-loop/history.md`，了解历史迭代上下文。

### Step 1: 本地开发与极速预检 (Code & Pre-check)
1. 根据当前目标或上一轮分析结论，修改 Rust 源码。
2. 执行本地预检脚本：
   ```bash
   bash .claude/skills/rust-ci-dev-loop/scripts/loop_driver.sh precheck
   ```
3. 若失败（编译错误、借用检查失败、Clippy 警告），**直接在本地修复并重跑 Step 1**，切勿推给 CI。

### Step 2: 推送并监控云端构建 (Push & Watch)
1. 规范提交代码并推送到当前开发分支（提交信息使用 `wip(loop): <简要说明>`）。
2. 调用驱动脚本监控最近一次 GitHub Actions 构建：
   ```bash
   bash .claude/skills/rust-ci-dev-loop/scripts/loop_driver.sh watch
   ```
3. **分支处理**：
   - 若脚本返回失败，它会自动输出 CI 的 `--log-failed` 核心报错。分析云端特有错误（如跨平台依赖缺失、链接器错误、Release 优化引发的问题），**直接跳转回 Step 1**，并计入 1 次循环消耗。
   - 若构建成功，进入 Step 3。

### Step 3: 拉取产物与受控本地运行 (Fetch & Run)
1. 调用驱动脚本拉取最新构建产物并在超时保护下运行测试：
   ```bash
   # 用法: fetch_run <产物名/Tag> <二进制文件名> <超时秒数> [程序运行参数...]
   bash .claude/skills/rust-ci-dev-loop/scripts/loop_driver.sh fetch_run dev-latest <bin_name> 60 <args...>
   ```
2. 脚本会自动注入 `RUST_LOG=debug`、`RUST_BACKTRACE=1`，将全量输出保存至 `.local-logs/run_<timestamp>.log`，并在终端打印：**退出码、运行耗时、报错摘要、日志尾部**。

### Step 4: 根因分析与记忆沉淀 (Analyze & Record)
1. 结合运行结果、堆栈信息（含 `dev-release` 保留的行号）及性能耗时进行分析。
2. **强制动作**：向 `.agent-loop/history.md` 追加本轮记录：
   ```markdown
   ### Iteration #<N> - <Timestamp>
   - **Commit**: <short_sha>
   - **改动要点**: ...
   - **CI 状态**: 成功 / 失败
   - **本地运行结果**: Exit Code <X>, 耗时 <Y>s, 日志路径 `.local-logs/...`
   - **根因诊断**: ...
   - **下一步行动**: [继续修复 / 达成目标结束 / 触发熔断请求人工介入]
   ```

### Step 5: 闭环决策 (Decide)
- **达成目标**：向用户汇报最终验证结果、关键性能/行为指标及所有改动摘要。
- **未达目标且轮次 < 3**：带着明确的新假设返回 **Step 1**。
- **未达目标且轮次 == 3**：停止推送，列出已排除的假设和当前卡点，请求用户指示。
