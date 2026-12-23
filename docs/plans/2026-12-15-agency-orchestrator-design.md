# 专家团编排机制与能力自补全设计（2026-12-15）

> 本文把本轮「三层模型 + 编排器 + 能力缺口自动创建闭环」的设计转为正式说明，落地为两组纯数据/纯函数模块与一组编排/装配模块。
> 所有结论来自已通过的交接件与设计冻结契约；实现事实以源码与实测为准，本文不替代门禁报告。

## 1. 背景与目标

现状缺口有三：能力只写在角色文档的散文里，程序无法计算「某个任务缺哪个能力」；专家团没有注册表，只能临时拼角色；自动生成智能体没有权限闸门。

本轮目标是补齐上述三点，但严格保持 additive：不改内核的 agent 循环，不新建第二个运行时生命周期所有者，不引入反向依赖。合成走模板与确定性构造，不做真实模型驱动的自由合成；不新增守护进程端点；不改既有的十四个内置角色与团队权限模型。

> **2026-12-22 修订**：用户显式要求扩展权限车道并优化专家团内容，故上句"不改十四个内置角色与团队权限模型"的约束被覆盖：内置角色表由十四扩到十九，新增五个专家角色（操作、全栈、解题、逆向、数据），现有十四个角色的权限档均未改动；权限枚举新增 Shell 车道，对应父节点最高档，子节点得以继承父节点完整权限（全工作区加命令行，仍保留凭据门与敏感路径门）；团队模板由八扩到十一。详见编排器交接件设计文档的修订记录。
>
> **2026-12-23 修订**：覆盖率口径改为显式携带授予档（§5），缺口处置闭环实际接线（§6、§12.3），派发车道改为从父授予档派生（§8、§11）。冻结契约未改：能力注册表 trait 仍为 find、coverage、module，授权感知入口以固有方法 coverage_with_grant 提供。

## 2. 三层模型

模型自上而下分三层，每层一种数据形状，转换函数为纯函数：

| 层 | 数据形状 | 职责 |
|----|----------|------|
| 能力模块 | `CapabilityModule` | 描述一项可复用能力：输入、输出、工具、权限档、模型档、前置条件、成功标准、成本提示、来源 |
| 智能体 | `AgentSpec` | 描述一个可派发成员：类别、权限档、能力集合、工具、输入产物、输出产物、成功标准 |
| 专家团 | `TeamSpec` | 描述一支团队：成员角色、拓扑、闸门集合 |

一份清单可同时生成三类消费面：调度侧 agent 定义、团队角色画像条目、外部子代理画像。转换在能力层产出结构体，写文件由命令行层负责。

## 3. 目录与落点

两组目录分居两个 crate，依赖方向单向：编排侧可依赖能力侧，反之不可，且两侧都不得依赖命令行与守护进程。

能力侧目录 `crates/rustcode-capabilities/src/agency/` 含七个文件：

| 文件 | 职责 |
|------|------|
| `crates/rustcode-capabilities/src/agency/mod.rs` | 模块根与统一导出；提供环境开关读取函数 |
| `crates/rustcode-capabilities/src/agency/manifest.rs` | 清单 v1 的解析与序列化，枚举定义与非法值拒绝 |
| `crates/rustcode-capabilities/src/agency/capability.rs` | 冻结 id 别名、能力模块、匹配结果与内置条目 |
| `crates/rustcode-capabilities/src/agency/registry.rs` | 能力注册表与团队注册表，匹配、按授予档分类覆盖、团队模板解析与校验 |
| `crates/rustcode-capabilities/src/agency/gap.rs` | 缺口汇总、策略梯与权限上限常量 |
| `crates/rustcode-capabilities/src/agency/synthesize.rs` | 确定性合成、模板、来源记录与哈希 |
| `crates/rustcode-capabilities/src/agency/validation.rs` | 六道闸门、失败报告与黑名单 |

编排侧目录 `crates/rustcode-coding/src/agency/` 含七个文件：

| 文件 | 职责 |
|------|------|
| `crates/rustcode-coding/src/agency/mod.rs` | 模块根与集中导出，收敛跨层引用点 |
| `crates/rustcode-coding/src/agency/planner.rs` | 任务节点、任务图与确定性拓扑排序 |
| `crates/rustcode-coding/src/agency/dispatch.rs` | 把任务图翻译为派发信封，只产参数不执行 |
| `crates/rustcode-coding/src/agency/orchestrator.rs` | 冻结的编排 trait 与确定性实现、越级拦截 |
| `crates/rustcode-coding/src/agency/gate.rs` | 门禁判决折叠与判决报告 |
| `crates/rustcode-coding/src/agency/feedback.rs` | 统计指标与只读优化候选 |
| crates/rustcode-coding/src/agency/run.rs | 顶层编排入口、按授予档计算覆盖与缺口处置闭环 |

## 4. 冻结契约

以下类型、枚举与 trait 的签名在接口冻结后不得改动。

权限档 `PermissionTier` 为有序五档，由低到高为 `P0Read < P1ScopedWrite < P2Shell < P3Network < P4Credential`；序关系仅由派生声明给出，禁止另造比较函数。

冻结的数据类型及要点：

| 符号 | 要点 |
|------|------|
| `CapabilityReq` | 能力需求：标识、所需权限档、所需产物 |
| `CapabilityMatch` | 匹配结果：能力、成员、置信度、匹配档 |
| `MatchTier` | 匹配档，精确高于语义高于组合 |
| `GapKind` | 缺口四类，见下节 |
| `CapabilityGap` | 单条缺口，含需求、类别与最佳匹配 |
| `CoverageReport` | 覆盖汇总：所需数、已覆盖数、缺口列表 |
| `Strategy` | 处置策略五档，见策略梯一节 |
| `Provenance` | 来源：任务号、模型、提示哈希、父版本、校验报告 |
| `ValidationReport` | 校验结果：是否通过、逐闸门三元组 |

冻结的三个 trait 及方法：

| trait | 方法 | 约束 |
|-------|------|------|
| `CapabilityRegistry` | `find · coverage · module` | 纯函数，不读文件、不访问网络、不调用模型 |
| `TeamRegistry` | `resolve · compose · validate` | 意图解析确定性，合成排序去重，校验内部一致性 |
| `Orchestrator` | `plan · dispatch · gate · observe` | 派发只产信封参数，依赖只留在任务图内 |

能力注册表与团队注册表的内置实现分别由 `BuiltinCapabilityRegistry` 与 `BuiltinTeamRegistry` 提供，均为确定性构造。

## 5. 匹配与缺口分类

能力匹配分三档，按优先级排序为 `exact > semantic > composed`，档内按置信度降序。覆盖计算把需求分成四类：`missing · insufficient · permission-blocked · conflicting`；完全命中不产生缺口。

**覆盖率口径（2026-12-23 修订）**：覆盖判定必须带授予档。冻结 trait 的 coverage 等价于授予档 P4Credential（不施加额外授权限制，保持旧口径）；需要执行权限约束的入口（如 run）必须调用 BuiltinCapabilityRegistry::coverage_with_grant(&reqs, granted_tier)：当需求权限档或最佳命中能力模块的权限档高于授予档时，即使能力标识精确命中也判为 permission-blocked，不得计入已覆盖；choose_strategy 随之给出 Escalate，不产出合成候选。

专家团目录是一张固定顺序的「关键字 → 角色 → 能力标识 → 拓扑」规则表 `TEAM_TEMPLATES`。意图解析对未知输入返回空结果，不猜测、不静默兜底；合成由匹配结果排序去重生成团队，空匹配产出空团队后由校验显式拒绝。

## 6. 策略梯与自补全闭环

缺口处置按 `Reuse → Extend → Specialize → Synthesize → Escalate` 严格取档，安全条件先短路：达到凭证档、越级、超过合成上限、冲突或权限阻断时直接升级人工。闭环步骤为：

1. 由能力需求与授予档计算覆盖报告（coverage_with_grant），得到缺口集合；越权能力以 permission-blocked 进入缺口，而非计入已覆盖。
2. dispose_gaps（rustcode_coding::agency::run）逐条调用 `choose_strategy` 选择处置档位，产出 GapDisposition。
3. 仅 Synthesize 档调用 `synthesize` 基于模板确定性构造智能体规格：凭证档与超上限直接失败，不静默降级。
4. 合成结果经六道闸门 validate 校验（工具白名单取三模板工具并集，能力白名单取内置能力并集加该缺口自身能力标识，权限与边界门保持失败即关闭）；通过后由 build_provenance 附带来源记录，提示哈希由 `prompt_hash` 对确定性输入计算，不接受外部传入。校验不通过时候选为空，不降级放行。
5. 本轮产出是纯数据 dispositions，由 AgencyRun 与命令行输出，不自动写入注册表或执行派发；入库与来源版本管理（仅追加新版本，回滚切换历史版本并另记来源）仍属显式所有权决策。

权限上限有单一来源：合成上限 `SYNTHESIS_TIER_CAP` 固定为外壳档；编排侧另有更保守的规划上限 `PLANNER_TIER_CAP`，实际生效值为授予档、合成上限与规划上限三者取最小。

清单 v1 的字段集合为 `id · category · permission_tier · capabilities · tools · input_artifacts · output_artifacts · success_criteria`，未知字段、缺失字段、重复字段与非法权限档一律拒绝；解析采用无需外部依赖的最小子集，超出子集直接报错。

## 7. 六道闸门

六道闸门 `V1 · V2 · V3 · V4 · V5 · V6` 逐一产出「闸门号、是否通过、原因」三元组，汇总为校验报告，任一失败即整体不通过。全部采用失败即关闭语义：

- 第一道：清单结构完整、必填字段非空、能力标识可解析。
- 第二道：权限单调，拒绝凭证档、网络档、越级与回填授予档。
- 第三道：工具白名单为主判据，未知工具与空白工具名拒绝。
- 第四道：边界不可变，独立于白名单的硬闸，命中禁用清单即拒，无默认放行。
- 第五道：派发信封结构自洽，角色在内置角色表内、依赖指向图内、无环、成员间无直连。
- 第六道：影子运行只产出判据数据结构，校验阶段不触发真实派发或网络。

`ShadowRunCriteria` 仅承载第六道判据的结构，本轮不执行。工具比对前统一做裁剪、转小写与分隔符折叠，禁用清单同步归一化；失败原因使用固定模板，不回填候选可控文本。禁用清单 `FORBIDDEN_TOOLS` 涵盖敏感路径、凭证外壳、审批门与放宽、作用域自改、安全门自身、约束文件写入、注册表自改与网络出站；保守子串清单 `FORBIDDEN_TOOL_FRAGMENTS` 作为补充，可能误拒将来合法的相近工具名，需安全角色复审，不放宽默认放行。

## 8. 编排接口与派发

规划是纯函数：由意图关键词规则生成任务图 `TaskGraph`，读在前写在后建立依赖，节点为 `TaskNode`，可经 `topo_sort` 做确定性拓扑排序并检测环与悬空依赖。

确定性编排实现 `DeterministicOrchestrator` 在构造期注入授予档且之后只读，派发前先校验任务图：全合规则原图转发，存在越级节点则过滤到合规子集，全部越级返回空信封列表。派发函数把任务图翻译为派发信封 `delegate`，信封字段与团队工具的可接受形状一致；派发只构造参数，不调用任何工具、不启动任何成员、不改变运行时。

角色表为十九值封闭枚举（2026-12-22 修订），新智能体标识仍无法直接作为角色传入。派发车道由父编排器的授予档派生，而非按每个节点单独定档：P0Read 映射只读 explorer，P1ScopedWrite 映射限定写 worker，P2Shell 映射外壳 operator（全工作区加命令行，凭据门与敏感路径门仍失败即关闭）。子节点继承父权限，不再因节点自身规划档较低而被降级拦截；节点权限档仅由 validate_plan 用于越级检查。依赖顺序由拓扑排序独立校验，派发保持全函数，不静默丢节点。

## 9. 默认关闭与可达性

能力默认关闭：环境开关 `RUSTCODE_AGENCY` 仅有白名单取值视为开启，缺省为关闭，且不读取配置、不触发初始化。读取函数为 `agency_enabled`。

与契约设计的差异说明：设计阶段设想用条件编译特性控制导出，但两个 crate 当前均无该特性；为避免默认构建漏检，主会话裁决改为在两个库根文件各加一行无条件导出 `pub mod agency`，由环境读取函数提供开关落点。其直接后果是：设计冻结时没有任何命令行入口挂载，能力仅作为库应用接口可达；2026-12-18 已通过 §12.3 打通命令行 dry-run 入口，真实派发仍由主会话执行。

## 10. 安全红线

- 生成智能体权限档永不超过外壳档，网络档与凭证档一律拒绝，凭证候选走升级人工且不入库。
- 禁用工具至少覆盖安全门挂载与配置、凭证外壳、审批门与放宽、约束文件写入（含版本库钩子与配置）；`deny_sensitive_paths`、`worker_scope_gate`、`request_approval` 之类工具不得以任何变体进入生成成员的工具集合。
- 所有闸门失败即关闭；空匹配、全越级、空白名单均返回拒绝或空结果，不制造假成功。
- 来源记录字段完整，提示哈希系统计算，父版本只允许引用已入库成员。

## 11. 验证与已知限制

实测验证由主会话统一执行，覆盖格式化、静态检查与目标模块单测，能力侧与编排侧合计六十四个单测通过。2026-12-23 复测：能力侧注册表 11 项与编排侧 agency 41 项单测通过，全工作区编译与静态检查（严格警告即错误）通过，命令行在 P0 与 P2 授予档下的覆盖率口径实测符合 §5。

已知限制如下，均不构成放行阻断，但需在后续接线或评审中处理：

- 角色为十九值封闭枚举（2026-12-22 修订，含 Shell 车道），派发按父授予档映射到既有车道，仍无法把动态合成的智能体标识直接作为角色传入。
- 团队规格与智能体规格均无作用域字段，团队校验无法做作用域重叠校验。
- 来源记录仅为内存结构，无持久化与回滚执行链路。
- 环境开关默认关闭；命令行挂载见 §12.3（已打通 dry-run 入口，真实派发仍由主会话执行）。
- 影子运行只产出数据结构，不执行真实判据。
- 提示哈希使用标准库 `DefaultHasher`，不承诺跨编译器版本稳定，若需长期持久化须另评。

## 12. 后续增补（2026-12-18）

本节记录在本设计冻结之后追加的三项实现，均保持 additive、不改冻结契约。

### 12.1 权限拦截修复：预授权门接入运行时

原 `PermissionRuleGate` 所在文件既未在 `tools/mod.rs` 声明为模块、也无任何装配点，是彻底死代码；用户声明的 `[permissions]` 规则不会生效，叠加 `task` 工具在“含 worker”时整体判为 Risky、审批按精确 JSON 参数授权（每次派发参数不同，“Always” 几乎不可能命中），表现为“专家团总要求完全权限、反复被拦截”。

修复：1) 在 `rustcode-capabilities` 中将 `permission_rules` 声明为正式模块；2) 在 `rustcode-config` 增加 `[permissions] allow/deny` 配置（`PermissionConfig`，缺省为空）；3) 在 `rustcode-coding::parts::assemble` 中，于硬边界与 CC PreToolUse 之后、各便利门与 `ApprovalMiddleware` 之前注册该门——规则只能跳过弹窗，不能越过安全边界；4) 为 `task` 工具增加基于 scope 的结构化匹配，放行语义为「批次内**所有** worker 的 scope 都被某条 allow 规则覆盖」，任一未覆盖即回落为弹窗；deny 优先、敏感路径即使命中 allow 仍弹窗。规则为空时行为与改动前逐字节一致。

### 12.2 可嵌入专家团类型

参考 `agency-agents-zh` 按“部门/岗位”组织智能体的方式，把常见专家团落在能力注册表（`TEAM_TEMPLATES`）与内置能力目录（`BUILT_IN`）：

| 专家团 | 意图关键字 | 角色 | 复用能力 |
|---|---|---|---|
| `team-fullstack` | fullstack / frontend / backend / web app | fullstack-dev, analyst | api-design, frontend, persistence, test-design |
| `team-ctf` | ctf / exploit / pwn | ctf-solver, analyst | recon, exploit, crypto |
| `team-reverse` | reverse / binary / 逆向 / 反编译 | reverse-engineer, rust-implementer | static, refactor |
| `team-data` | data pipeline / etl / ingest | data-engineer, analyst | data-pipeline, schema-validate |
| 既有四团 | security / explore / rust / analysis | 见注册表 | 见注册表 |

每个能力模块含输入/输出/工具/权限档/模型档/前置条件/成功标准/成本提示，均 ≤ P2Shell 且不含边界门工具；职责边界由“关键规则 + 成功标准 + 禁用工具表”约束（对齐参考项目的 frontmatter + 正文结构 + lint 思路）。

### 12.3 按任务动态调度与可达入口

新增纯函数入口 `rustcode_coding::agency::run(intent, granted_tier, requested_capabilities)`：解析团队 → 规划任务图 → 校验授予档 → 产出派发信封 → 折叠门禁判决 → 观测反馈 → 按授予档计算能力缺口覆盖报告（coverage_with_grant，见 §5）→ 由 `choose_strategy` 与 dispose_gaps 逐缺口执行策略梯与合成校验，产出 dispositions。越级与未知意图一律失败即关闭，不产出信封。

CLI 挂载：`RUSTCODE_AGENCY=1 rustcode agency "<intent>" --cap <id> --tier p0|p1|p2` 打印团队、任务图、派发信封、缺口报告与逐缺口处置及校验后的合成候选（dry-run，只产参数、不执行工具、不写注册表）；未开启开关时命令直接拒绝。动态调度即由“意图 → 团队解析 → 任务图 → 信封 → 主会话执行”实现，执行权始终留在主会话，编排层不持有运行时生命周期。

## 13. 术语一致性

本文统一采用下列中文表述对应英文符号：能力模块、智能体、专家团、能力需求、匹配结果、缺口、覆盖报告、策略梯、合成模板、来源记录、校验报告、任务图、派发信封、门禁判决、优化候选、权限档、授予档、失败即关闭、降维映射。英文符号与类型名保持原样，中文叙述中重复出现时不再加代码标记。
