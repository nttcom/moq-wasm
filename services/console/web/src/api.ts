export type ConsoleApp = {
  appId: string
  name: string | null
  createdAt: number | null
  rotatedAt: number | null
  demo?: true
}

export type Me = {
  email: string
  relayUrl: string | null
  ingestHost: string | null
}

/** An owner also renames and deletes the project and manages its members. */
export type Role = 'owner' | 'member'

export type ConsoleProject = {
  projectId: string
  name: string
  createdAt: number
  /** The caller's role in the project. */
  role: Role
}

export type Member = {
  email: string
  role: Role
  addedAt: number
}

export type AppWithSecret = {
  app: ConsoleApp
  secret: string
}

export type TokenScope = {
  publish?: string
  subscribe?: string
  ttlSeconds: number
}

export type IssuedToken = {
  token: string
  expiresAt: number
}

export type StreamKey = {
  keyId: string
  name: string | null
  namespace: string
  createdAt: number
}

export type StreamKeyWithSecret = {
  streamKey: StreamKey
  secret: string
}

export type Series = {
  t: number[]
  series: Record<string, (number | null)[]>
}

export type Usage = {
  traffic: Series
  relays: { relay_id: string; sent_bytes: number; received_bytes: number; sessions: number }[]
  namespaces: { namespace: string; sent_bytes: number; received_bytes: number }[]
  sessions: {
    relay_id: string
    session_id: string
    sent_bytes: number
    received_bytes: number
    rtt_ms: number
    first_seen_ms: number
    last_seen_ms: number
  }[]
}

export type RecordingState = 'starting' | 'recording' | 'stopping' | 'finished' | 'failed'

export type JobState = {
  state: 'waiting' | 'running' | 'done' | 'skipped' | 'failed'
  error: string | null
}

export type TranscriptSegment = {
  speaker: string
  start_ms: number
  end_ms: number
  text: string
}

export type Transcript = {
  version: number
  asr: string
  origin_unix_us: number
  segments: TranscriptSegment[]
}

export type PassageHit = {
  kind: 'speech' | 'visual'
  speaker?: string
  start_ms: number
  text?: string
  source?: string
  thumbnail?: string
  score: number
}

export type RecordingHits = {
  recording_id: string
  room: string
  recorded_at_ms: number
  score: number
  passages: PassageHit[]
}

export type Recording = {
  id: string
  requested_at_ms: number | null
  namespace_prefix: string
  format?: 'mp4' | 'moq'
  state: RecordingState
  error: string | null
  members: { namespace: string; started_at_ms: number; finished: boolean; error: string | null }[]
  files: { name: string; size_bytes: number }[]
  transcript: JobState | null
  cover_frame: string | null
}

export class ApiError extends Error {
  constructor(
    readonly status: number,
    readonly code: string
  ) {
    super(code)
  }
}

const messages: Record<string, string> = {
  unauthenticated: '本人を確認できませんでした。ページを開き直してください。',
  forbidden: 'この操作は受け付けられませんでした。ページを開き直してください。',
  registry_unavailable: '登録簿を読み書きできませんでした。しばらくしてから試してください。',
  no_app: 'この app は見つかりません。ページを開き直してください。',
  no_project: 'このプロジェクトは見つかりません。ページを開き直してください。',
  not_owner: 'この操作はプロジェクトのオーナーだけができます。',
  last_owner: 'オーナーが 1 人だけのため、外したり役割を変えたりできません。先に別のメンバーをオーナーにしてください。',
  no_member: 'このメンバーは見つかりません。ページを開き直してください。',
  already_member: 'このメールアドレスはすでにメンバーです。',
  invalid_email: 'メールアドレスの形が正しくありません。',
  too_many_members: 'メンバーは 1 つのプロジェクトに 50 人まで追加できます。',
  too_many_projects: '1 つのメールアドレスが参加できるプロジェクトは 10 個までです。',
  project_has_apps: 'app が残っているプロジェクトは削除できません。先に app をすべて削除してください。',
  too_many_apps: 'app は 1 つのプロジェクトに 20 個まで作れます。使っていない app を削除してください。',
  too_many_stream_keys: 'ストリームキーは 1 つの app に 20 個まで作れます。使っていないキーを削除してください。',
  no_stream_key: 'このストリームキーは見つかりません。ページを開き直してください。',
  invalid_name: '名前は 1〜64 文字で、改行などの制御文字は使えません。',
  invalid_path: 'パスは「/」で区切った空でない名前で、255 文字までです。',
  no_scope: '配信か視聴の少なくとも一方を許可してください。',
  invalid_ttl: '期限は 24 時間までで指定してください。',
  invalid_request: 'リクエストの形が正しくありません。',
  invalid_range: '期間は 7 日以内で指定してください。',
  no_transcript: 'この録画には文字起こしがありません。',
  invalid_query: '検索語は 1〜1000 文字で指定してください。',
  search_unavailable: '録画の検索は有効になっていません。',
  search_failed: '検索できませんでした。しばらくしてから試してください。',
  observability_unavailable: '通信量を読めませんでした。しばらくしてから試してください。',
  recorder_unavailable: '録画を読めませんでした。しばらくしてから試してください。',
  no_recording: 'この録画は見つかりません。ページを開き直してください。',
  recording_not_replayable: 'この録画は再生できません。',
  replay_busy: '同時に再生できる録画の数が上限に達しています。しばらくしてから試してください。'
}

export function describeError(error: unknown): string {
  if (error instanceof ApiError) {
    return messages[error.code] ?? `予期しないエラーです（${error.status} ${error.code}）。`
  }
  return 'コンソールに接続できませんでした。ページを開き直してください。'
}

async function request<T>(method: string, path: string, body?: unknown): Promise<T> {
  const headers: Record<string, string> = { 'X-Console-Request': '1' }
  if (body !== undefined) {
    headers['Content-Type'] = 'application/json'
  }
  const response = await fetch(path, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body)
  })
  if (!response.ok) {
    const data = (await response.json().catch(() => ({}))) as { error?: string }
    throw new ApiError(response.status, data.error ?? 'unknown')
  }
  return (response.status === 204 ? undefined : await response.json()) as T
}

const appPath = (appId: string) => `/api/apps/${encodeURIComponent(appId)}`
const projectPath = (projectId: string) => `/api/projects/${encodeURIComponent(projectId)}`
const memberPath = (projectId: string, email: string) =>
  `${projectPath(projectId)}/members?${new URLSearchParams({ email })}`

export const api = {
  me: () => request<Me>('GET', '/api/me'),
  listProjects: () => request<{ projects: ConsoleProject[] }>('GET', '/api/projects'),
  createProject: (name: string) => request<{ project: ConsoleProject }>('POST', '/api/projects', { name }),
  renameProject: (projectId: string, name: string) =>
    request<{ project: ConsoleProject }>('PATCH', projectPath(projectId), { name }),
  deleteProject: (projectId: string) => request<void>('DELETE', projectPath(projectId)),
  listApps: (projectId: string) => request<{ apps: ConsoleApp[] }>('GET', `${projectPath(projectId)}/apps`),
  createApp: (projectId: string, name: string) =>
    request<AppWithSecret>('POST', `${projectPath(projectId)}/apps`, { name }),
  members: (projectId: string) =>
    request<{ members: Member[]; role: Role }>('GET', `${projectPath(projectId)}/members`),
  addMember: (projectId: string, email: string, role: Role) =>
    request<{ member: Member }>('POST', `${projectPath(projectId)}/members`, { email, role }),
  changeRole: (projectId: string, email: string, role: Role) =>
    request<{ member: Member }>('PATCH', memberPath(projectId, email), { role }),
  removeMember: (projectId: string, email: string) => request<void>('DELETE', memberPath(projectId, email)),
  issueToken: (appId: string, scope: TokenScope) => request<IssuedToken>('POST', `${appPath(appId)}/tokens`, scope),
  rotateSecret: (appId: string) => request<AppWithSecret>('POST', `${appPath(appId)}/secret`),
  renameApp: (appId: string, name: string) => request<{ app: ConsoleApp }>('PATCH', appPath(appId), { name }),
  deleteApp: (appId: string) => request<void>('DELETE', appPath(appId)),
  usage: (appId: string, fromMs: number, toMs: number, points: number) =>
    request<Usage>('GET', `${appPath(appId)}/usage?from=${fromMs}&to=${toMs}&points=${points}`),
  recordings: (appId: string) => request<{ recordings: Recording[] }>('GET', `${appPath(appId)}/recordings`),
  transcript: (appId: string, id: string) =>
    request<Transcript>('GET', `${appPath(appId)}/recordings/${encodeURIComponent(id)}/transcript`),
  searchRecordings: (appId: string, q: string) =>
    request<{ results: RecordingHits[] }>('GET', `${appPath(appId)}/search?${new URLSearchParams({ q })}`),
  warmUpSearch: (appId: string) => request<void>('POST', `${appPath(appId)}/search/warm-up`),
  streamKeys: (appId: string) => request<{ streamKeys: StreamKey[] }>('GET', `${appPath(appId)}/stream-keys`),
  createStreamKey: (appId: string, key: { namespace: string; name?: string }) =>
    request<StreamKeyWithSecret>('POST', `${appPath(appId)}/stream-keys`, key),
  deleteStreamKey: (appId: string, keyId: string) =>
    request<void>('DELETE', `${appPath(appId)}/stream-keys/${encodeURIComponent(keyId)}`)
}

export function recordingFileUrl(appId: string, id: string, name: string): string {
  return `${appPath(appId)}/recordings/${encodeURIComponent(id)}/file?name=${encodeURIComponent(name)}`
}

export function recordingFrameUrl(appId: string, id: string, thumbnail: string): string {
  const name = thumbnail.split('/').pop() ?? ''
  return `${appPath(appId)}/recordings/${encodeURIComponent(id)}/frames/${encodeURIComponent(name)}`
}

export function formatBytes(bytes: number): string {
  const units = ['B', 'KB', 'MB', 'GB', 'TB']
  let value = bytes
  let unit = 0
  while (value >= 1000 && unit < units.length - 1) {
    value /= 1000
    unit += 1
  }
  const digits = value >= 100 || unit === 0 ? 0 : 1
  return `${Number(value.toFixed(digits))} ${units[unit]}`
}

export function formatUnixTime(seconds: number | null): string {
  if (seconds === null) {
    return '—'
  }
  const date = new Date(seconds * 1000)
  const pad = (value: number) => String(value).padStart(2, '0')
  return `${date.getFullYear()}/${pad(date.getMonth() + 1)}/${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`
}

export function errorDetail(error: unknown): string {
  const message = error instanceof Error ? error.message : String(error)
  return message ? `（${message}）` : ''
}
