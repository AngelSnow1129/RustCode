# DevEnv 快速上手

> RustCode 二次开发环境速查表。平台中立、零遥测；LLM 一律走你自己配置的第三方 OpenAI/Anthropic 兼容端点（自带密钥）。
> 完整说明见 [`docs/dev-env-setup.md`](docs/dev-env-setup.md)。

## 一键搭建

```bash
bash scripts/dev-env-quickstart.sh --with-opencode
```

## 已装工具

| 工具 | 命令 | 版本 |
|------|------|------|
| Node 运行时 | `node -v` | v24.20.0 |
| Rust 工具链 | `rustc -V` | 1.98.0 |
| Codex（可选） | `codex -V` | 0.151.0 |
| Claude（可选） | `claude -V` | 2.1.251 |
| opencode（可选） | `opencode -V` | 1.18.25 |

## 关键配置文件

- `~/.bashrc` — PS1=DevEnv、第三方密钥（环境变量）、PATH、镜像加速
- `~/.cargo/config.toml` — rsproxy 镜像
- `~/.config/opencode/opencode.json` — 第三方 OpenAI 兼容端点（example.com 占位）
- `~/.rustcode/config.toml` — RustCode provider 配置（第三方 BYO）

## 常用命令

```bash
cargo build                  # 构建
cargo test --workspace       # 全量测试
cargo clippy --workspace --all-targets   # lint
cargo run                    # TUI（包名是 rustcode，勿用 -p rustcode-cli）
cargo run -p rustcode -- -p "..."        # headless
```

## 模型密钥

通过环境变量注入，切勿硬编码或提交真实值：

```bash
export MY_PROVIDER_API_KEY="sk-your-own-key"   # 在 ~/.rustcode/config.toml 用 ${MY_PROVIDER_API_KEY} 引用
```

## 加速镜像（可选）

- npm: `https://registry.npmmirror.com`
- cargo: `https://rsproxy.cn`（sparse index 镜像源）
- GitHub: `https://ghfast.top` (opencode 下载)

## 开发循环基线（Rust 推进方式）

总体循环：**本地开发 → GitHub 流水线自动编译构建 → 下载 release 产物本地运行测试 → 本地分析与再开发 → 回到起点**。
本地只做快速反馈与根因定位；**可发布产物以 CI 为准**，不在本地手工"凑"产物代替流水线。

### 1. 本地开发

- WebUI 先行：`webui/dist/` 不入库，缺它时二进制的 webui 页面返回 `webui not built`：
  `./scripts/build-webui.sh`
- 分层验证（4GiB 容器优先不链接的检查，避免全量链接 OOM）：
  ```bash
  cargo check -p <crate> --all-targets
  cargo test  -p <crate> --lib <filter>
  cargo clippy -p <crate> --all-targets
  ```
- 本地只验证受影响 crate；workspace 全量测试与门禁留给流水线。

### 2. GitHub 流水线自动编译构建

- 推 `dev` 触发 `.github/workflows/check.yml` / `ci.yml`（lint、测试、构建门禁）。
- 需要发布产物时打 tag：`git tag v<version> && git push github v<version>` →
  `.github/workflows/build.yml` 交叉编译 8 平台、创建 GitHub Release，并刷新 `latest.json`
  与 `release/index.json`。注意 `github` remote 才触发 GitHub Actions；`origin` 是 gitcode 镜像。
- 只验证流水线、不发布：用 `workflow_dispatch` 且 `publish=false`。

### 3. 下载 release 产物本地运行测试（复用一键安装脚本）

- 直接复用 `scripts/install.sh`——与最终用户 `curl | sh` 走同一条路径，不必另写下载/校验逻辑：
  ```bash
  RUSTCODE_VERSION=v<version> \
  RUSTCODE_RELEASE_BASE="https://<host>/<repo>/releases/download" \
  bash scripts/install.sh
  ```
  脚本已内置平台探测、manifest 的 sha256+size 校验、镜像回退与 smoke test。
- 校验安装结果：`rustcode --version`。**以 release 产物为准**，不是本地 `cargo build` 的结果。
- 若只想验证升级器：配置 `RUSTCODE_UPDATE_MANIFEST_URL`（下载基址未设时会自动复用
  `RUSTCODE_RELEASE_BASE`），运行 `rustcode upgrade`；详见主 README「手动更新」。

### 4. 本地分析与再开发

- 把 release 产物上复现的问题带回源码定位；若只在 release 产物出现（编译 profile、特性开关、
  嵌入资源差异），优先核对 `scripts/build-webui.sh` 与 CI 环境。
- 修复后回到第 1 步，每次只推进一个可验证的小改动，避免未验证变更跨批次累积。

### 关键约束

- 发布产物只来自 CI；本地 `cargo build --release` 仅用于开发自测，不作为发布依据。
- 4GiB 本地容器：`cargo check` 优先；`cargo test` 全量链接易 OOM，放 CI；子代理不要跑 cargo
  （idle-timeout 且可能留下半截改动）。
- 推 `dev` 若被自动发布钩子中止（arm64 交叉编译 OOM），用
  `RUSTCODE_AUTO_RELEASE=off RUSTCODE_PREPUSH_RELEASE=off git push origin dev`
  仅推代码，发布留给 CI。
