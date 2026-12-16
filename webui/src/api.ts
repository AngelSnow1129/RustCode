// Task 12 — API client for rustcode webui

// Read the one-time token from URL; never persist to localStorage
const token = new URLSearchParams(location.search).get('token') ?? '';

function authHeaders(): Record<string, string> {
  // X-RustCode-Client tells the daemon which client kind is connecting
  // (resolve_client_mode -> SessionMode::Webui); sent regardless of token.
  const h: Record<string, string> = { 'X-RustCode-Client': 'webui' };
  if (token) h.Authorization = 'Bearer ' + token;
  return h;
}

/** Current session token (from the page URL). */
export function getToken(): string {
  return token;
}

/**
 * A failed HTTP response named by status and the daemon's own message. Callers
 * must show the reason instead of a bare `HTTP 409` or a JSON parse error from
 * an error body cast to the success type.
 */
export class ApiCallError extends Error {
  status: number;
  code?: string;
  constructor(message: string, status: number, code?: string) {
    super(message);
    this.name = 'ApiCallError';
    this.status = status;
    this.code = code;
  }
}

/** Read a successful JSON body, or throw an `ApiCallError` naming the failure. */
async function readJson<T>(r: Response): Promise<T> {
  if (!r.ok) {
    const e = (await r.json().catch(() => ({}))) as { error?: string; code?: string };
    throw new ApiCallError(e.error || `HTTP ${r.status} ${r.url}`, r.status, e.code);
  }
  return r.json() as Promise<T>;
}

export type SSEEvent =
  | { type: 'runtime_info'; provider: string; model: string }
  | { type: 'session_assigned'; session_id: string }
  | { type: 'text'; content: string }
  | { type: 'reasoning'; content: string }
  | { type: 'tool_start'; id: string; name: string; arguments: unknown }
  | { type: 'tool_output'; chunk: string }
  | { type: 'tool_progress'; id: string; progress: string }
  | { type: 'tool_result'; id: string; name: string; output: string; success: boolean; duration_ms: number }
  | { type: 'tokens'; prompt: number; completion: number; total: number }
  | { type: 'permission_request'; session_id: string; tool_name: string; reason: string; call_id: string; arguments: unknown }
  | UserInputRequestEvent
  | { type: 'done'; tokens: unknown; tool_calls: unknown; session_id: string; stats?: TurnStats; stop_reason?: string; message?: string }
  | { type: 'stopped' }
  | { type: 'error'; message: string }
  | { type: 'warning'; message: string }
  | { type: 'persistence_warning'; message: string }
  | { type: 'rate_limited'; reset_at_display: string; reset_label: string; secs_until_reset: number | null; auto_resuming: boolean; server_message?: string | null }
  | PolicyInterventionEvent
  // Artifact events: the daemon's ArtifactDetector strips fenced code blocks from
  // TextDelta and emits them as separate artifact_start / artifact_content / artifact_end
  // events (see ArtifactDetector in crates/rustcode-daemon/src/lib.rs). Without handling
  // these, code block content is silently lost in the WebUI while the TUI sees it fine.
  | { type: 'artifact_start'; id: string; artifact_type: string; language?: string | null; title?: string | null }
  | { type: 'artifact_content'; id: string; content: string }
  | { type: 'artifact_end'; id: string }
  | { type: 'command_output'; text: string };

export interface ModelInfo {
  provider: string;
  model: string;
  provider_type: string;
  is_default: boolean;
  /** Whether this concrete model endpoint accepts `reasoning_effort`.
   *  The effort selector is shown only when true. */
  effort_applicable: boolean;
  /** Current effort: 'low' | 'medium' | 'high' | 'max' | null (model default). */
  reasoning_effort: string | null;
  /** The effort LEVELS this endpoint exposes (subset of low/medium/high/max,
   *  canonical order). The selector shows only these; an unrestricted endpoint
   *  lists all four (never empty). */
  effort_levels: string[];
}

export async function getModels(): Promise<ModelInfo[]> {
  const r = await fetch('/models', { headers: authHeaders() });
  if (!r.ok) throw new Error(`list models failed: ${r.status}`);
  const body: unknown = await r.json();
  if (!Array.isArray(body)) throw new Error('list models returned an invalid payload');
  return body as ModelInfo[];
}

/** A base64-encoded image attachment (no data-URL prefix). */
export interface ImageData {
  media_type: string;
  data: string;
}

export interface StreamChatBody {
  message: string;
  session_id?: string;
  request_id?: string;
  working_dir?: string;
  provider?: string;
  images?: ImageData[];
  approval_mode?: ApprovalMode;
}

export async function stopChat(requestId: string): Promise<void> {
  const resp = await fetch('/chat/stop', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify({ session_id: requestId }),
  });
  if (!resp.ok) throw new Error(`stop chat failed: ${resp.status}`);
}

export async function getActiveChatSessions(): Promise<string[]> {
  const resp = await fetch('/chat/active', { headers: authHeaders() });
  if (!resp.ok) throw new Error(`active chats failed: ${resp.status}`);
  const body: unknown = await resp.json();
  if (!Array.isArray(body) || !body.every((entry) => typeof entry === 'string')) {
    throw new Error('active chats returned an invalid payload');
  }
  return body;
}

/**
 * Detach a local `/chat` stream without orphaning its daemon operation.
 *
 * Session switches cannot keep consuming the old SSE response, but aborting
 * fetch alone does not prove the daemon turn stopped. Abort the local reader
 * immediately, then use the existing cancellation endpoint; callers must
 * surface rejection because the old turn may still own the runtime.
 */
export async function cancelDetachedChat(
  requestId: string,
  controller: AbortController,
): Promise<void> {
  controller.abort();
  await stopChat(requestId);
}

export async function streamChat(
  body: StreamChatBody,
  onEvent: (event: SSEEvent) => void,
  signal?: AbortSignal,
): Promise<void> {
  const resp = await fetch('/chat', {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      ...authHeaders(),
    },
    body: JSON.stringify(body),
    signal,
  });

  if (!resp.ok) {
    throw new Error(`HTTP ${resp.status} ${resp.statusText}`);
  }

  const reader = resp.body!.getReader();
  const decoder = new TextDecoder();
  let buffer = '';
  let terminalSeen = false;

  const emit = (event: SSEEvent) => {
    if (event.type === 'done' || event.type === 'stopped' || event.type === 'error') {
      terminalSeen = true;
    }
    onEvent(event);
  };

  while (true) {
    const { done, value } = await reader.read();
    if (done) break;

    buffer += decoder.decode(value, { stream: true });

    // Split on double-newline (SSE event boundaries)
    const parts = buffer.split('\n\n');
    // The last part may be an incomplete event — keep it in buffer
    buffer = parts.pop() ?? '';

    for (const part of parts) {
      // Find the data: line within the event block
      const dataLine = part
        .split('\n')
        .find((line) => line.startsWith('data:'));
      if (!dataLine) continue;

      const jsonStr = dataLine.slice('data:'.length).trim();
      if (!jsonStr) continue;

      try {
        const parsed = JSON.parse(jsonStr) as SSEEvent;
        emit(parsed);
      } catch {
        // Ignore malformed lines (keep-alive comments, etc.)
      }
    }
  }

  // Process any trailing content in the buffer
  if (buffer.trim()) {
    const dataLine = buffer
      .split('\n')
      .find((line) => line.startsWith('data:'));
    if (dataLine) {
      const jsonStr = dataLine.slice('data:'.length).trim();
      if (jsonStr) {
        try {
          const parsed = JSON.parse(jsonStr) as SSEEvent;
          emit(parsed);
        } catch {
          // Ignore
        }
      }
    }
  }

  if (signal?.aborted) {
    const error = new Error('chat stream aborted');
    error.name = 'AbortError';
    throw error;
  }
  if (!terminalSeen) {
    throw new Error('chat stream ended before an authoritative terminal event');
  }
}

export async function respondPermission(
  sessionId: string,
  decision: 'allow' | 'deny' | 'always_allow' | 'allow_persist',
  toolName?: string,
): Promise<{ success: boolean }> {
  const resp = await fetch('/chat/permission', {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      ...authHeaders(),
    },
    body: JSON.stringify({ session_id: sessionId, decision, tool_name: toolName }),
  });
  // A request that did not land throws: the card must stay up to be answered
  // again. `success: false` means the question is already gone and is returned
  // for the caller to close on.
  return readJson<{ success: boolean; error?: string }>(resp);
}

export interface EnhancePromptResponse {
  success: boolean;
  enhanced?: string | null;
  error?: string | null;
}

/**
 * One-shot prompt enhancement (webui "增强提示词" star button). Sent to the daemon,
 * which runs the draft through the configured default provider and returns the
 * improved prompt. Stateless: never touches the session transcript.
 */
export async function enhancePrompt(body: {
  prompt: string;
  context?: string;
}): Promise<EnhancePromptResponse> {
  const resp = await fetch('/enhance_prompt', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify(body),
  });
  if (!resp.ok) throw new Error(`enhance prompt failed: ${resp.status}`);
  return (await resp.json()) as EnhancePromptResponse;
}

// --- Session types ---

export interface SessionMeta {
  id: string;
  name: string;
  working_dir: string;
  created_at: number;
  updated_at: number;
  message_count: number;
  file_size?: number;
  /** How the session started: `manual` | `scheduled` | `im`. Absent on
   *  responses from older daemons (treated as manual). */
  origin?: string;
}

export interface SessionMetaWithProject extends SessionMeta {
  project_hash: string;
}

export interface ToolCallInfo {
  id: string;
  name: string;
  arguments: string;
  display: string;
}

export interface ToolResultInfo {
  call_id: string;
  success: boolean;
  summary: string;
  line_count: number;
}

export interface SessionMessage {
  role: 'system' | 'user' | 'assistant' | 'tool';
  content: string;
  synthetic?: boolean;
  internal_origin?: string;
  internalOrigin?: string;
  tool_calls?: ToolCallInfo[];
  tool_result?: ToolResultInfo;
  artifacts?: unknown;
  images?: ImageData[];
  /** Epoch ms for the message's completed turn. Older sessions without a native
   *  transcript omit it; the UI must not replace it with the current wall clock. */
  created_at?: number;
}

export interface SessionDetail {
  id: string;
  name: string;
  working_dir: string;
  created_at: number;
  updated_at: number;
  message_count: number;
  messages: SessionMessage[];
}

// NOTE: `/sessions` caps at the 50 most-recent sessions ACROSS ALL projects.
// For a project's full history use listProjectSessions; for finding a session
// anywhere use searchSessions. This capped list is only for cross-project
// lookups where 50 is enough (e.g. URL-restore of a recent session).
export async function listSessions(): Promise<SessionMetaWithProject[]> {
  const resp = await fetch('/sessions', { headers: authHeaders() });
  return resp.json();
}

// A single project's sessions, UNCAPPED (reads one bucket directly). This is
// what the sidebar shows — the global `/sessions` cap would otherwise starve a
// project of its own history when many other projects have newer sessions.
// The endpoint returns bare SessionMeta; every row is in `projectHash`, so we
// stamp it back on for the client's project-scoped dedup/filter.
export async function listProjectSessions(projectHash: string): Promise<SessionMetaWithProject[]> {
  const resp = await fetch(`/projects/${encodeURIComponent(projectHash)}/sessions`, {
    headers: authHeaders(),
  });
  if (!resp.ok) throw new Error(`list project sessions failed: ${resp.status}`);
  const list: SessionMeta[] = await resp.json();
  return list.map((m) => ({ ...m, project_hash: projectHash }));
}

// Cross-project session search by name, UNCAPPED. Backs the search modal so it
// can find a session in ANY project (the sidebar list itself is per-project).
export async function searchSessions(q: string): Promise<SessionMetaWithProject[]> {
  const resp = await fetch(`/sessions/search?q=${encodeURIComponent(q)}`, {
    headers: authHeaders(),
  });
  if (!resp.ok) throw new Error(`search sessions failed: ${resp.status}`);
  return resp.json();
}

// Resolve a (short) session id to its full record across all projects, UNCAPPED.
// URL-restore only has a short id from the address bar; the capped `/sessions`
// can't locate an older session. Returns null when nothing matches.
export async function resolveSession(id: string): Promise<SessionMetaWithProject | null> {
  const resp = await fetch(`/sessions/resolve/${encodeURIComponent(id)}`, {
    headers: authHeaders(),
  });
  if (resp.status === 404) return null;
  if (!resp.ok) throw new Error(`resolve session failed: ${resp.status}`);
  return resp.json();
}

export interface CreateSessionResponse {
  id: string;
  name: string;
  working_dir: string;
  project_hash: string;
  created_at: number;
}

export async function createSession(
  workingDir?: string,
  title?: string,
  sync?: boolean,
): Promise<CreateSessionResponse> {
  const body: Record<string, string | boolean> = {};
  if (workingDir) body.working_dir = workingDir;
  if (title) body.title = title;
  // 仅在 webui 开启同步时让后端广播会话切换，使 sync 模式 TUI 跟随新建（issue #850）。
  if (sync) body.sync = true;
  const resp = await fetch('/sessions', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify(body),
  });
  if (!resp.ok) throw new Error(`create session failed: ${resp.status}`);
  return resp.json();
}

export async function renameSession(
  projectHash: string,
  sessionId: string,
  name: string,
): Promise<void> {
  const resp = await fetch(
    `/projects/${encodeURIComponent(projectHash)}/sessions/${encodeURIComponent(sessionId)}/rename`,
    {
      method: 'PATCH',
      headers: { 'Content-Type': 'application/json', ...authHeaders() },
      body: JSON.stringify({ name }),
    },
  );
  if (!resp.ok) throw new Error(`rename failed: ${resp.status}`);
}

export class DeleteSessionError extends Error {
  readonly code?: string;

  constructor(message: string, code?: string) {
    super(message);
    this.name = 'DeleteSessionError';
    this.code = code;
  }
}

export async function deleteSession(
  projectHash: string,
  sessionId: string,
): Promise<void> {
  const resp = await fetch(
    `/projects/${encodeURIComponent(projectHash)}/sessions/${encodeURIComponent(sessionId)}`,
    { method: 'DELETE', headers: authHeaders() },
  );
  if (!resp.ok) {
    const payload: unknown = await resp.json().catch(() => undefined);
    const errorValue =
      payload && typeof payload === 'object' && 'error' in payload
        ? (payload as { error: unknown }).error
        : undefined;
    const codeValue =
      payload && typeof payload === 'object' && 'code' in payload
        ? (payload as { code: unknown }).code
        : undefined;
    const detail =
      typeof payload === 'string'
        ? payload
        : typeof errorValue === 'string'
          ? errorValue
          : undefined;
    const code = typeof codeValue === 'string' ? codeValue : undefined;
    throw new DeleteSessionError(detail || `delete failed: ${resp.status}`, code);
  }
}

// --- Config types ---

export interface ProviderInfo {
  name: string;
  type: string;
  model: string;
  supports_vision: boolean;
  supports_vision_override: boolean | null;
  base_url?: string;
  has_api_key: boolean;
  requires_login?: boolean;
  is_default: boolean;
  context_window?: number;
}

export interface ProviderAccountInfo {
  id: string;
  provider: string;
  display_name?: string;
  type: string;
  base_url?: string;
  has_api_key: boolean;
  model_ids: string[];
  legacy: boolean;
  managed: boolean;
}

export interface ProviderPresetInfo {
  id: string;
  display_name: string;
  type: string;
  default_base_url?: string;
  requires_api_key: boolean;
  /** Missing when a newer WebUI is temporarily paired with an older daemon. */
  model_source?: 'embedded' | 'discovery_api' | 'manual';
}

export interface DiscoveredModelInfo {
  id: string;
  name?: string;
  context_window?: number;
  max_tokens?: number;
}

export interface NotificationConfigInfo {
  enabled: boolean;
  min_duration_secs: number;
  bell: boolean;
}

export interface ConfigInfo {
  path: string;
  default_provider: string;
  default_workdir?: string;
  providers: ProviderInfo[];
  /** Reusable connection identities. API keys are intentionally never returned. */
  provider_accounts?: ProviderAccountInfo[];
  /** Compiled provider catalog shared with the TUI add-provider flow. */
  provider_presets?: ProviderPresetInfo[];
  /** 完成通知配置；旧 daemon 未暴露时为 undefined，前端回退默认值。 */
  notifications?: NotificationConfigInfo;
}

export async function getConfig(): Promise<ConfigInfo> {
  const resp = await fetch('/config', { headers: authHeaders() });
  return resp.json();
}

/** Trigger a hot-reload of config from disk (POST /config/reload). */
export async function postConfigReload(): Promise<void> {
  const resp = await fetch('/config/reload', {
    method: 'POST',
    headers: authHeaders(),
  });
  if (!resp.ok) throw new Error(`config reload failed: ${resp.status}`);
}

// --- Projects types ---

export interface ProjectInfo {
  hash: string;
  name: string;
  working_dir: string;
  description?: string;
  session_count: number;
  created_at: number;
  last_updated: number;
}

export async function getProjects(): Promise<ProjectInfo[]> {
  const resp = await fetch('/projects', { headers: authHeaders() });
  if (!resp.ok) throw new Error(`list projects failed: ${resp.status}`);
  const body: unknown = await resp.json();
  if (!Array.isArray(body)) throw new Error('list projects returned an invalid payload');
  return body as ProjectInfo[];
}

// --- Current project state ---

export interface ProjectState {
  working_dir: string;
  previous_dir?: string;
  recent_dirs?: string[];
  name?: string;
  // Physical session-bucket hash for `working_dir`. The sidebar scopes its
  // list by this (not the mutable `working_dir` string) so sessions whose
  // stored working_dir was restamped can't leak across projects.
  project_hash?: string;
}

export async function getProject(): Promise<ProjectState> {
  const resp = await fetch('/project', { headers: authHeaders() });
  return resp.json();
}


// --- MCP server status ---

export interface McpServerInfo {
  name: string;
  status: string;
  tool_count?: number;
  error?: string;
}

export interface McpStatusInfo {
  servers: McpServerInfo[];
  /** Whether the current project is trusted for MCP. Absent on older daemons — treat as untrusted. */
  trusted?: boolean;
  /** Names of MCP servers withheld because the project is untrusted. Absent on older daemons — treat as empty. */
  blocked?: string[];
}

export async function getMcpStatus(): Promise<McpStatusInfo> {
  const resp = await fetch('/mcp/status', { headers: authHeaders() });
  if (!resp.ok) throw new Error(`mcp status failed: ${resp.status}`);
  return resp.json();
}

// --- IM channel bindings (read-only views of `rustcode_config::im_store`) ---

export interface ImBindingInfo {
  platform: string;
  chat_id: string;
  project: string;
  session_id: string;
  created_at: number;
  updated_at: number;
}

export interface ImOverviewInfo {
  enabled: boolean;
  total: number;
  by_platform: Record<string, number>;
}

export async function getImStatus(): Promise<ImBindingInfo[]> {
  const resp = await fetch('/im/status', { headers: authHeaders() });
  if (!resp.ok) throw new Error(`im status failed: ${resp.status}`);
  return resp.json();
}

export async function getImOverview(): Promise<ImOverviewInfo> {
  const resp = await fetch('/im/overview', { headers: authHeaders() });
  if (!resp.ok) throw new Error(`im overview failed: ${resp.status}`);
  return resp.json();
}

// --- IM records tree (platform -> project -> session_id), read-only ---

/** One project node of an IM platform: the bound sessions live under it. */
export interface ImProjectNode {
  project: string;
  binding_count: number;
  session_count: number;
  last_active_at?: number | null;
  bindings: ImBindingInfo[];
}

/** One platform node: configured even with zero bindings, so the records
 *  browser can show "known/configured but unused" channels. */
export interface ImPlatformNode {
  platform: string;
  known_platform: boolean;
  configured: boolean;
  channel_enabled: boolean;
  binding_count: number;
  project_count: number;
  last_active_at?: number | null;
  projects: ImProjectNode[];
}

export interface ImBindingsInfo {
  enabled: boolean;
  total: number;
  platforms: ImPlatformNode[];
}

/** Query filters for the records tree; empty/undefined means "no filter". */
export interface ImBindingsQuery {
  platform?: string;
  project?: string;
  session_id?: string;
}

export async function getImBindings(query: ImBindingsQuery = {}): Promise<ImBindingsInfo> {
  const params = new URLSearchParams();
  if (query.platform) params.set('platform', query.platform);
  if (query.project) params.set('project', query.project);
  if (query.session_id) params.set('session_id', query.session_id);
  const qs = params.toString();
  const url = qs ? `/im/bindings?${qs}` : '/im/bindings';
  const resp = await fetch(url, { headers: authHeaders() });
  if (!resp.ok) throw new Error(`im bindings failed: ${resp.status}`);
  return resp.json();
}

// ---------------------------------------------------------------------------
// IM channel configuration API
// ---------------------------------------------------------------------------

/// One configured IM channel, exactly as it is stored (credential fields hold
/// the raw `env:` reference spelling, never an expanded secret).
export interface ImChannelInfo {
  index: number;
  position: number;
  platform: string;
  known_platform: boolean;
  credentials: Record<string, string>;
  required: string[];
  project: string;
  enabled: boolean;
  allow_senders: string[];
}

export interface ImChannelsInfo {
  enabled: boolean;
  channels: ImChannelInfo[];
}

export interface ImChannelInput {
  platform: string;
  project: string;
  enabled: boolean;
  client_id?: string | null;
  client_secret?: string | null;
  app_id?: string | null;
  app_secret?: string | null;
  bot_id?: string | null;
  secret?: string | null;
  allow_senders?: string[] | null;
}

export async function getImChannels(): Promise<ImChannelsInfo> {
  const resp = await fetch('/im/channels', { headers: authHeaders() });
  if (!resp.ok) throw new Error(`im channels failed: ${resp.status}`);
  return resp.json();
}

/// Replace the whole channel list. Mirrors the config file: the UI edits a
/// document, the server validates the result.
export async function putImChannels(body: {
  enabled: boolean;
  channels: ImChannelInput[];
}): Promise<ImChannelsInfo> {
  const resp = await fetch('/im/channels', {
    method: 'PUT',
    headers: { ...authHeaders(), 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  });
  if (!resp.ok) throw new Error(`im channels save failed: ${resp.status}`);
  return resp.json();
}

export async function deleteImChannel(index: number): Promise<ImChannelsInfo> {
  const resp = await fetch(`/im/channels/${index}`, {
    method: 'DELETE',
    headers: authHeaders(),
  });
  if (!resp.ok) throw new Error(`im channel delete failed: ${resp.status}`);
  return resp.json();
}

export async function postImEnabled(enabled: boolean): Promise<ImChannelsInfo> {
  const resp = await fetch('/im/enabled', {
    method: 'POST',
    headers: { ...authHeaders(), 'Content-Type': 'application/json' },
    body: JSON.stringify({ enabled }),
  });
  if (!resp.ok) throw new Error(`im enabled failed: ${resp.status}`);
  return resp.json();
}

/// Verdict of one connectivity test (`POST /im/channels/test`). The server
/// message is already localized server-side; `endpoint_host` is display-only.
export interface ImTestResult {
  ok: boolean;
  platform: string;
  message: string;
  endpoint_host?: string;
}

export async function testImChannel(index: number): Promise<ImTestResult> {
  const resp = await fetch('/im/channels/test', {
    method: 'POST',
    headers: { ...authHeaders(), 'Content-Type': 'application/json' },
    body: JSON.stringify({ index }),
  });
  // 400/404 carry a localized `{error}` body (missing credential / stale
  // index) -- surface that instead of a bare status code.
  if (!resp.ok) {
    const body = (await resp.json().catch(() => null)) as { error?: string } | null;
    throw new Error(body?.error || `im channel test failed: ${resp.status}`);
  }
  return resp.json();
}


/** Trust the current project for MCP servers, then rebuild the MCP registry. */
export async function postLiveMcpTrust(): Promise<{ ok: boolean; error?: string }> {
  const resp = await fetch('/live/mcp/trust', {
    method: 'POST',
    headers: authHeaders(),
  });
  return resp.json();
}

// --- User-invocable skills (for the input "+" attach menu) ---

export interface SkillInfo {
  name: string;
  description: string;
}

export async function getSkills(): Promise<SkillInfo[]> {
  const resp = await fetch('/skills', { headers: authHeaders() });
  return resp.json();
}

// --- Schedule tasks (read-only projection of the daemon task registry) ---

/** Schedule rule, tagged by `kind` (daily | weekly | hourly | interval | cron).
 *  Variant fields stay optional so an unknown future kind still type-checks. */
export interface ScheduleRule {
  kind: string;
  time?: string;
  weekday?: number;
  every_minutes?: number;
  expr?: string;
}

/** One persisted task. Mirrors `rustcode_config::schedule::ScheduleTask`;
 *  `Option<T>` fields are nullable on the wire and optional for older daemons. */
export interface ScheduleTask {
  id: string;
  title: string;
  prompt: string;
  cwd: string;
  schedule: ScheduleRule;
  permission_mode: string;
  notify: string;
  enabled: boolean;
  created_at: number;
  last_run_at?: number | null;
  last_status?: string | null;
  last_run_id?: string | null;
  depends_on: string[];
  triggers: string[];
}

/** One run of a task. Mirrors `rustcode_config::schedule::RunRecord`;
 *  status/trigger stay strings so a new enum variant is not a client break. */
export interface RunRecord {
  run_id: string;
  task_id: string;
  status: string;
  trigger: string;
  started_at: number;
  finished_at?: number | null;
  exit_code?: number | null;
  session_id?: string | null;
  summary?: string | null;
}

/** GET /schedule/tasks — every registered task (bare array; [] when empty). */
export async function listScheduleTasks(): Promise<ScheduleTask[]> {
  const resp = await fetch('/schedule/tasks', { headers: authHeaders() });
  if (!resp.ok) throw new Error(`list schedule tasks failed: ${resp.status}`);
  return resp.json();
}

/** GET /schedule/tasks/:id/runs?limit=N — most recent runs (bare array).
 *  Omitting `limit` lets the daemon apply its default page (20); it clamps to
 *  100 and rejects 0 with 400. 404 means unknown task, not "no runs yet". */
export async function listScheduleTaskRuns(id: string, limit?: number): Promise<RunRecord[]> {
  const qs = limit === undefined ? '' : `?limit=${encodeURIComponent(String(limit))}`;
  const resp = await fetch(`/schedule/tasks/${encodeURIComponent(id)}/runs${qs}`, {
    headers: authHeaders(),
  });
  if (!resp.ok) throw new Error(`list schedule task runs failed: ${resp.status}`);
  return resp.json();
}

// --- Remote access (LAN / virtual-LAN tunnel) status ---

/** Detected virtual-LAN / tunnel client (field name kept for wire compatibility). */
export interface PgyInfo {
  installed: boolean;
  ipv4: string | null;
}

export interface TunnelStatus {
  bind_host: string;
  port: number;
  /** server bound to a non-loopback address (reachable by other devices) */
  reachable: boolean;
  pgy: PgyInfo;
  /** ready-to-use remote URL (virtual-LAN ip + token); null when not usable */
  remote_url: string | null;
  /** SVG string of the QR code for remote_url; null when not usable */
  qr_svg: string | null;
}

export async function getTunnelStatus(): Promise<TunnelStatus> {
  const resp = await fetch('/tunnel/status', { headers: authHeaders() });
  if (!resp.ok) throw new Error(`tunnel status failed: ${resp.status}`);
  return resp.json();
}

// --- Provider CRUD ---

export interface CreateProviderBody {
  name: string;
  type: string;       // 'openai' | 'claude' | 'ollama'
  model: string;
  api_key?: string;
  base_url?: string;
  context_window?: number;
  set_default?: boolean;
}

export async function createProvider(body: CreateProviderBody): Promise<unknown> {
  const r = await fetch('/providers', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify(body),
  });
  if (!r.ok) { const e = await r.json().catch(() => ({})); throw new Error((e as any).error || `HTTP ${r.status}`); }
  return r.json();
}

export interface CreateAccountModelBody {
  selection_id?: string;
  model: string;
  display_name?: string;
  context_window?: number;
  max_tokens?: number;
  supports_vision?: boolean;
}

export async function createModelsForAccount(
  account: string,
  models: CreateAccountModelBody[],
): Promise<{ created: string[]; config: ConfigInfo }> {
  const r = await fetch(`/provider-accounts/${encodeURIComponent(account)}/models`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify({ models }),
  });
  if (!r.ok) {
    const e = await r.json().catch(() => ({}));
    throw new Error((e as { error?: string }).error || `HTTP ${r.status}`);
  }
  return r.json();
}

export async function discoverProviderModels(body: {
  type: string;
  base_url: string;
  api_key?: string;
  provider_name?: string;
}): Promise<DiscoveredModelInfo[]> {
  const r = await fetch('/providers/discover-models', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify(body),
  });
  if (!r.ok) {
    const e = await r.json().catch(() => ({}));
    throw new Error((e as { error?: string }).error || `HTTP ${r.status}`);
  }
  const payload = await r.json() as { models?: unknown };
  if (!Array.isArray(payload.models)) throw new Error('model discovery returned an invalid payload');
  return payload.models as DiscoveredModelInfo[];
}

export async function deleteProvider(name: string): Promise<void> {
  const r = await fetch(`/providers/${encodeURIComponent(name)}`, { method: 'DELETE', headers: authHeaders() });
  if (!r.ok) { const e = await r.json().catch(() => ({})); throw new Error((e as any).error || `HTTP ${r.status}`); }
}

export interface UpdateProviderBody {
  // 重命名：传新 name 即把该 provider 改名（后端按 key 迁移并修正默认项）；省略=保持原名。
  name?: string;
  type?: string;
  model?: string;
  // 省略字段=保持不变；传字符串=覆盖。
  api_key?: string;
  base_url?: string;
  context_window?: number;
}

/** PATCH /providers/:name —— 部分更新已有 provider（可改名：body.name 传新名）。 */
export async function updateProvider(name: string, body: UpdateProviderBody): Promise<unknown> {
  const r = await fetch(`/providers/${encodeURIComponent(name)}`, {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify(body),
  });
  if (!r.ok) { const e = await r.json().catch(() => ({})); throw new Error((e as any).error || `HTTP ${r.status}`); }
  return r.json();
}

/** POST /providers/:name/default —— 设为默认 provider。 */
export async function setDefaultProvider(name: string): Promise<unknown> {
  const r = await fetch(`/providers/${encodeURIComponent(name)}/default`, {
    method: 'POST',
    headers: authHeaders(),
  });
  if (!r.ok) { const e = await r.json().catch(() => ({})); throw new Error((e as any).error || `HTTP ${r.status}`); }
  return r.json();
}

// --- Filesystem browsing ---

export interface FsFileMeta {
  name: string;
  /** File size in bytes. */
  size: number;
  /** True when the daemon's binary sniff (NUL / control-byte heuristic) flags the file. */
  is_binary: boolean;
}

export interface FsListResult {
  path: string;
  dirs: string[];
  /** Regular files in the directory (webui file picker). */
  files?: string[];
  /** 向后兼容新增：旧 daemon 不返回此字段，消费方须按可选处理。 */
  file_meta?: FsFileMeta[];
}

export async function listDir(path: string): Promise<FsListResult> {
  const resp = await fetch('/fs/list?path=' + encodeURIComponent(path), {
    headers: authHeaders(),
  });
  return resp.json();
}

export interface FsReadResult {
  path: string;
  content: string;
}

/**
 * Read a text file for the file-panel preview.
 *
 * Server-side containment is the real boundary (`/fs/read` refuses anything
 * outside the session working directory, any protected/secret path, oversized or
 * binary content, and refuses outright when the webui runs without auth). This
 * wrapper only surfaces the server's localized message, so callers must render
 * the thrown error rather than treating a failure as a silent no-op.
 */
export async function readFile(path: string, sessionId?: string): Promise<FsReadResult> {
  const params = new URLSearchParams({ path });
  if (sessionId) params.set('session_id', sessionId);
  const r = await fetch('/fs/read?' + params.toString(), { headers: authHeaders() });
  if (!r.ok) {
    const e = await r.json().catch(() => ({}));
    throw new Error((e as { error?: string }).error || `HTTP ${r.status}`);
  }
  return r.json();
}

/** One `@`-mention search hit: `path` is relative to the searched dir,
 * forward-slashed; directories end with `/`. */
export interface FsSearchMatch {
  path: string;
  is_dir: boolean;
}

export interface FsSearchResult {
  path: string;
  matches: FsSearchMatch[];
}

/** Recursive, gitignore-aware `@`-mention search under `dir`. `token` is the raw
 * text typed after `@` (may embed a scope like `src/apply`); the daemon splits
 * and matches it with the SAME cross-level substring logic as the CLI popup.
 * Pass an `AbortSignal` so a superseded keystroke's request can be cancelled. */
export async function searchFiles(
  dir: string,
  token: string,
  signal?: AbortSignal,
): Promise<FsSearchResult> {
  const resp = await fetch(
    '/fs/search?path=' + encodeURIComponent(dir) + '&q=' + encodeURIComponent(token),
    { headers: authHeaders(), signal },
  );
  return resp.json();
}

// --- Create directory ---

export async function mkdir(path: string): Promise<{ path: string }> {
  const r = await fetch('/fs/mkdir', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify({ path }),
  });
  if (!r.ok) { const e = await r.json().catch(() => ({})); throw new Error((e as any).error || `HTTP ${r.status}`); }
  return r.json();
}

/** Open an existing file inside the active session's bound working directory. */
export async function openWorkspaceFile(path: string, sessionId?: string): Promise<void> {
  const r = await fetch('/fs/open', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify({ path, session_id: sessionId }),
  });
  if (!r.ok) {
    const body = await r.json().catch(() => ({}));
    throw new Error((body as { error?: string }).error || `HTTP ${r.status}`);
  }
}

// --- Change working directory ---

export interface CdResponse {
  session_id?: string;
  success: boolean;
  message: string;
  current_dir: string;
  project_hash: string;
}

/** Switch the daemon's current working directory.
 *  Always updates the live project state (so a webui switch survives refresh);
 *  `setDefault` also persists it as the configured default (across restarts). */
export async function changeDir(path: string, setDefault = false): Promise<CdResponse> {
  const resp = await fetch('/cd', {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      ...authHeaders(),
    },
    body: JSON.stringify({ path, set_default: setDefault }),
  });
  return resp.json();
}

/** Delete a historical project and its sessions catalog. */
export async function deleteProject(hash: string): Promise<void> {
  const resp = await fetch(`/projects/${hash}`, {
    method: 'DELETE',
    headers: authHeaders(),
  });
  if (!resp.ok) {
    throw new Error(`deleteProject failed: ${resp.status}`);
  }
}


// --- Session detail (messages endpoint exists) ---

export async function getSession(
  projectHash: string,
  sessionId: string,
): Promise<SessionDetail> {
  const resp = await fetch(`/projects/${projectHash}/sessions/${sessionId}`, {
    headers: authHeaders(),
  });
  if (!resp.ok) {
    throw new Error(`getSession failed with status ${resp.status}`);
  }
  return resp.json();
}

// --- Live session (multi-tab real-time sync) ---

/** Approval mode: 'build' = interactive approval, 'plan' = read-only exploration,
 *  'bypass' = Auto (auto-approve everything). Mirrors the daemon `ApprovalMode`
 *  while preserving the established wire value. */
export type ApprovalMode = 'build' | 'plan' | 'bypass' | 'accept_edits';

export interface ApprovalModeResponse {
  ok: boolean;
  mode: ApprovalMode;
}

export interface TurnStats {
  duration_ms: number;
  rounds: number;
  tool_calls: number;
  prompt_tokens: number;
  completion_tokens: number;
  cached_tokens: number;
}

export type PolicyRecoveryAction =
  | 'complete_externally'
  | 'skip_step'
  | 'view_safe_instructions'
  | 'end_task';

export interface PolicyInterventionEvent {
  type: 'policy_intervention';
  intervention_id: number;
  code: string;
  actions: PolicyRecoveryAction[];
}

export type LiveWireEvent =
  | { type: 'snapshot'; messages: SessionMessage[]; session_id: string; project_hash: string; provider: string; mode: ApprovalMode }
  | { type: 'provider'; provider: string }
  | { type: 'reasoning_effort'; provider: string; effort: string | null; applicable: boolean }
  | { type: 'mode'; mode: ApprovalMode }
  | { type: 'user'; text: string; images?: ImageData[]; client_input_id?: string }
  | { type: 'text'; content: string }
  | { type: 'reasoning'; content: string }
  | { type: 'tool_start'; id: string; name: string; arguments: string }
  | { type: 'tool_output'; chunk: string }
  | { type: 'tool_progress'; id: string; progress: string }
  | { type: 'tool_result'; id: string; name: string; output: string; success: boolean; duration_ms: number }
  | { type: 'tokens'; prompt: number; completion: number; total: number }
  | { type: 'state'; running: boolean; stop_reason?: string; message?: string; stats?: TurnStats }
  | { type: 'error'; message: string }
  | { type: 'warning'; message: string }
  | { type: 'persistence_warning'; message: string }
  | { type: 'rate_limited'; reset_at_display: string; reset_label: string; secs_until_reset: number | null; auto_resuming: boolean; server_message?: string | null }
  | { type: 'permission_request'; tool_name: string; reason: string; call_id: string; arguments: string }
  | { type: 'user_input_request'; request_id: number; header: string; question: string; mode: 'single' | 'multiple' | 'text'; options: { label: string; description?: string }[] }
  | { type: 'user_input_resolved'; request_id: number }
  | PolicyInterventionEvent
  | { type: 'policy_intervention_resolved'; intervention_id: number; action: PolicyRecoveryAction }
  | { type: 'policy_intervention_cleared'; intervention_id: number }
  | { type: 'steered'; count: number; inputs: { text: string; images: ImageData[] }[]; client_input_ids: Array<string | null> }
  | { type: 'session_switched'; session_id: string }
  | { type: 'session_renamed'; session_id: string; name: string }
  | { type: 'working_dir'; working_dir: string }
  | { type: 'command_output'; text: string };

export async function streamLive(
  onEvent: (e: LiveWireEvent) => void,
  signal?: AbortSignal,
  sessionId?: string | null,
  // Called on every chunk received (events AND the 15s keepalive ping) so the
  // caller can run a staleness watchdog that reconnects a silently-dead stream.
  onActivity?: () => void,
): Promise<void> {
  const params = sessionId ? `?session_id=${encodeURIComponent(sessionId)}` : '';
  const resp = await fetch(`/live${params}`, { headers: authHeaders(), signal });
  if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
  const reader = resp.body!.getReader();
  const decoder = new TextDecoder();
  let buffer = '';
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    onActivity?.();
    buffer += decoder.decode(value, { stream: true });
    const parts = buffer.split('\n\n');
    buffer = parts.pop() ?? '';
    for (const part of parts) {
      const line = part.split('\n').find((l) => l.startsWith('data:'));
      if (!line) continue;
      const json = line.slice('data:'.length).trim();
      if (!json) continue;
      try { onEvent(JSON.parse(json) as LiveWireEvent); } catch { /* ignore keepalive */ }
    }
  }
}

export async function postLiveMessage(
  message: string,
  images?: ImageData[],
  provider?: string,
  sessionId?: string | null,
  clientInputId?: string,
): Promise<{
  disposition: 'started' | 'steered';
  generation: number;
  turn_id: number;
  provider?: string;
  providerChangeApplied?: boolean;
}> {
  const resp = await fetch('/live/message', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify({
      message,
      ...(images && images.length ? { images } : {}),
      ...(provider ? { provider } : {}),
      ...(sessionId ? { session_id: sessionId } : {}),
      ...(clientInputId ? { client_input_id: clientInputId } : {}),
    }),
  });
  if (!resp.ok) throw new Error(`send live message failed: ${resp.status}`);
  const body = await resp.json() as {
    accepted?: boolean;
    disposition?: 'started' | 'steered';
    generation?: number;
    turn_id?: number;
    provider?: string;
    provider_change_applied?: boolean;
    error?: string;
  };
  if (!body.accepted) throw new Error(body.error ?? 'live runtime rejected the message');
  // Compatibility with a daemon from before typed submit receipts. The old
  // response only said `accepted:true`; treating it as started avoids rolling
  // back an input the server has already accepted and duplicating it on retry.
  if (body.disposition === undefined) {
    return { disposition: 'started', generation: 0, turn_id: 0 };
  }
  if (
    (body.disposition !== 'started' && body.disposition !== 'steered') ||
    typeof body.generation !== 'number' ||
    typeof body.turn_id !== 'number'
  ) {
    throw new Error('live runtime returned an invalid submit receipt');
  }
  return {
    disposition: body.disposition,
    generation: body.generation,
    turn_id: body.turn_id,
    ...(typeof body.provider === 'string' ? { provider: body.provider } : {}),
    ...(typeof body.provider_change_applied === 'boolean'
      ? { providerChangeApplied: body.provider_change_applied }
      : {}),
  };
}

export async function postLiveStop(): Promise<void> {
  const resp = await fetch('/live/stop', {
    method: 'POST',
    headers: authHeaders(),
  });
  if (!resp.ok) throw new Error(`stop live chat failed: ${resp.status}`);
  const body = await resp.json() as { accepted?: boolean };
  if (!body.accepted) throw new Error('live runtime rejected the stop request');
}

/** Sync-mode manual compaction: dispatch a compaction against the shared live
 *  runtime. `accepted:false` means no live runtime is bound (nothing to compact). */
export async function postLiveCompact(): Promise<{ accepted: boolean }> {
  const resp = await fetch('/live/compact', {
    method: 'POST',
    headers: authHeaders(),
  });
  if (!resp.ok) throw new Error(`live compact failed: ${resp.status}`);
  const body = await resp.json() as { accepted?: boolean };
  return { accepted: body.accepted === true };
}

/** Ask the bound native runtime to resume an existing session. */
export async function postLiveSwitchSession(
  sessionId: string,
): Promise<{ ok: boolean; activeTurn: boolean; error?: string; sessionId?: string; forkedFrom?: string }> {
  const resp = await fetch('/live/switch_session', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify({ session_id: sessionId }),
  });
  if (!resp.ok) throw new Error(`switch live session failed: ${resp.status}`);
  const body = await resp.json() as {
    ok?: boolean; active_turn?: boolean; error?: string;
    session_id?: string; forked_from?: string;
  };
  return {
    ok: body.ok === true,
    activeTurn: body.active_turn === true,
    error: body.error,
    ...(body.session_id !== undefined ? { sessionId: body.session_id } : {}),
    ...(body.forked_from !== undefined ? { forkedFrom: body.forked_from } : {}),
  };
}

/** Sync-mode model switch: notify the daemon immediately when the dropdown
 *  changes (not just on send), so the TUI header and other tabs follow. */
export async function postLiveProvider(
  provider: string,
  sessionId?: string | null,
): Promise<{ ok: boolean; activeTurn: boolean; error?: string }> {
  const resp = await fetch('/live/provider', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify({ provider, ...(sessionId ? { session_id: sessionId } : {}) }),
  });
  if (!resp.ok) throw new Error(`switch live provider failed: ${resp.status}`);
  // A business rejection (e.g. active_turn) is NOT thrown — the caller reverts its
  // optimistic selection and shows a notice. Only transport failures throw.
  const body = await resp.json() as { ok?: boolean; active_turn?: boolean; error?: string };
  return { ok: body.ok === true, activeTurn: body.active_turn === true, error: body.error };
}

// --- /command endpoint ---

export type CommandResult =
  | { kind: 'undo'; undone: number }
  | { kind: 'remember'; scope: 'global' | 'project' }
  | { kind: 'forget'; removed: string[] }
  | { kind: 'memory'; global: string[]; project: string[] }
  | { kind: 'context'; used_tokens: number; total_messages: number; ctx_window: number; utilization: number; ctx_name: string }
  | { kind: 'compact'; applied: boolean; removed_messages: number; before_tokens: number; after_tokens: number }
  | { kind: 'whoami'; logged_in: boolean; username?: string; name?: string; email?: string }
  | { kind: 'status'; logged_in: boolean; username?: string; provider: string; model: string; working_dir: string; config_path: string; text: string }
  | { kind: 'config'; path: string; provider: string }
  | { kind: 'diff'; stat: string }
  | { kind: 'cost'; total_tokens: number; turn_count: number }
  | { kind: 'todo'; items: { status: string; content: string }[] }
  | { kind: 'error'; message: string };

export async function postCommand(body: {
  command: string;
  arg?: string;
  session_id?: string;
  working_dir?: string;
  project_hash?: string;
  provider?: string;
}): Promise<CommandResult> {
  const resp = await fetch('/command', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify(body),
  });
  if (!resp.ok) throw new Error(`command failed: ${resp.status}`);
  return resp.json();
}

/** Switch the approval mode (build / accept_edits / bypass / plan). Runtime
 *  session state — the next turn's PermissionDecider follows it; broadcast to
 *  other tabs. */
export async function postLiveMode(mode: ApprovalMode): Promise<ApprovalMode> {
  const resp = await fetch('/approval_mode', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify({ mode }),
  });
  if (!resp.ok) throw new Error(`switch mode failed: ${resp.status}`);
  const body = (await resp.json()) as ApprovalModeResponse;
  if (!body.ok) throw new Error('live runtime rejected the mode switch');
  return body.mode;
}

export async function getApprovalMode(): Promise<ApprovalMode> {
  const resp = await fetch('/approval_mode', { headers: authHeaders() });
  if (!resp.ok) throw new Error(`get mode failed: ${resp.status}`);
  const body = (await resp.json()) as ApprovalModeResponse;
  return body.mode;
}

/** Set `reasoning_effort` for a provider endpoint. `effort` is
 *  'low' | 'medium' | 'high' | 'max' | null (clear → model default).
 *  Persists to the provider config so the next turn (live or /chat) picks it up. */
export async function postLiveReasoningEffort(
  effort: string | null,
  provider?: string,
): Promise<void> {
  const resp = await fetch('/live/reasoning_effort', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify({
      reasoning_effort: effort,
      ...(provider ? { provider } : {}),
    }),
  });
  if (!resp.ok) throw new Error(`set live reasoning effort failed: ${resp.status}`);
  const body = await resp.json() as { ok?: boolean; error?: string };
  if (!body.ok) throw new Error(body.error ?? 'live runtime rejected reasoning effort');
}

export async function postLivePermission(
  decision: 'allow' | 'deny' | 'always_allow' | 'allow_persist',
  toolName?: string,
): Promise<{ accepted: boolean }> {
  const resp = await fetch('/live/permission', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify({ decision, tool_name: toolName }),
  });
  if (!resp.ok) throw new Error(`answer live permission failed: ${resp.status}`);
  return resp.json();
}

export interface UserInputQuestion {
  header: string;
  question: string;
  mode: 'single' | 'multiple' | 'text';
  options: { label: string; description?: string }[];
  /** Offer the "type your own answer" row (single/multiple). Absent ⇒ true. */
  custom?: boolean;
}

export interface UserInputResponseBody {
  declined: boolean;
  selected: string[];
  text: string | null;
}

export interface UserInputRequestEvent {
  type: 'user_input_request';
  request_id: number;
  /** Session correlation. Session-scoped `/live` events may also carry this field. */
  session_id?: string;
  header: string;
  question: string;
  mode: 'single' | 'multiple' | 'text';
  options: { label: string; description?: string }[];
  /// Present for a multi-question batch; the webui steps through these and posts
  /// one batched answer. Omitted for a single question (use the flat fields above).
  questions?: UserInputQuestion[];
  /// Offer the "type your own answer" row for a single question. Absent ⇒ true.
  custom?: boolean;
}

/** A structured-input wire event after Chat records which transport emitted it. */
export type RoutedUserInputRequest = UserInputRequestEvent & {
  response_transport: 'chat' | 'live';
};

export function isUserInputBatch(req: UserInputRequestEvent): boolean {
  return Array.isArray(req.questions) && req.questions.length > 0;
}

export type UserInputAnswer =
  | ({ request_id: number } & UserInputResponseBody)
  | { request_id: number; responses: UserInputResponseBody[] };

export async function postLiveUserInput(
  body: UserInputAnswer,
): Promise<{ accepted: boolean }> {
  const resp = await fetch('/live/user-input', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify(body),
  });
  if (!resp.ok) throw new Error(`answer live user input failed: ${resp.status}`);
  const result = await resp.json() as { accepted: boolean; error?: string };
  if (!result.accepted) {
    throw new Error(result.error ?? 'live runtime did not accept the user input answer');
  }
  return result;
}

export async function postLivePolicyInterventionResolution(
  interventionId: number,
  action: Exclude<PolicyRecoveryAction, 'view_safe_instructions'>,
): Promise<{ accepted: boolean }> {
  const resp = await fetch('/live/policy-intervention', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify({ intervention_id: interventionId, action }),
  });
  if (!resp.ok) throw new Error(`resolve live policy intervention failed: ${resp.status}`);
  const result = await resp.json() as { accepted: boolean; error?: string };
  if (!result.accepted) {
    throw new Error(result.error ?? 'live runtime did not accept the policy intervention resolution');
  }
  return result;
}

export async function postChatUserInput(
  sessionId: string,
  body: UserInputAnswer,
): Promise<{ accepted: boolean }> {
  const resp = await fetch('/chat/user-input', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders() },
    body: JSON.stringify({ session_id: sessionId, ...body }),
  });
  if (!resp.ok) throw new Error(`answer chat user input failed: ${resp.status}`);
  const result = await resp.json() as { accepted: boolean; error?: string };
  if (!result.accepted) {
    throw new Error(result.error ?? 'chat runtime did not accept the user input answer');
  }
  return result;
}

/**
 * Answer a structured-input request through the transport that emitted it.
 * A scoped `/live` event also has a `session_id`, so endpoint selection must
 * use the explicit client-side transport marker rather than field presence.
 */
export function postUserInputAnswer(
  req: RoutedUserInputRequest,
  body: UserInputAnswer,
): Promise<{ accepted: boolean }> {
  if (req.response_transport === 'chat') {
    if (!req.session_id) {
      return Promise.reject(new Error('chat user input request is missing session_id'));
    }
    return postChatUserInput(req.session_id, body);
  }
  return postLiveUserInput(body);
}
