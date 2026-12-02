export interface ProcessInfo {
  pid: number
  process_name: string
}

export interface PortSubscription {
  port: number
  mode: string
  hit_count?: number | undefined
}

export interface SessionInfo {
  session_id: string
  target: string
  started_at: string
  mirrord_version: string
  is_operator: boolean
  processes: ProcessInfo[]
  port_subscriptions: PortSubscription[]
  config?: Record<string, unknown>
  key?: string | null
  namespace?: string | null
  context?: string | null
}

export interface KubeContext {
  name: string
  namespace: string | null
}

export interface ContextsResponse {
  current: string | null
  contexts: KubeContext[]
}

export interface NamespacesResponse {
  context: string | null
  namespaces: string[]
}

// Matches Rust MonitorEvent with #[serde(tag = "type", rename_all = "snake_case")]
export type MonitorEvent =
  | { type: 'file_op'; path: string | null; operation: string }
  | { type: 'dns_query'; host: string }
  | { type: 'incoming_request'; method: string; path: string; host: string }
  | {
      type: 'outgoing_connection'
      address: string
      port: number
      chaos_rule?: string | null
    }
  | {
      type: 'port_subscription'
      port: number
      mode: string
      hit_count?: number | undefined
    }
  | { type: 'env_var'; vars: string[] }
  | { type: 'layer_connected'; pid: number; process_name: string }
  | { type: 'layer_disconnected'; pid: number }

interface OperatorSessionHttpFilter {
  headerFilter?: string | null
  pathFilter?: string | null
  allOf?: OperatorSessionHttpFilter[] | null
  anyOf?: OperatorSessionHttpFilter[] | null
}

export interface OperatorSessionOwner {
  username: string
  k8sUsername: string
}

interface OperatorSessionTarget {
  kind: string
  name: string
  container: string
}

export interface OperatorLockedPort {
  port: number
  kind: string
  filter?: string | null
  hitCount?: number
}

export interface OperatorQueueSplits {
  sqs: number
  rabbitmq: number
  kafka: number
}

// Lifecycle of a preview environment.
export type PreviewPhase =
  | 'initializing'
  | 'waiting'
  | 'ready'
  | 'failed'
  | 'idle'
  | 'unknown'

export interface OperatorPreviewSession {
  id: string
  key: string
  namespace: string
  target: OperatorSessionTarget | null
  createdAt: string
  durationSecs?: number
  phase: PreviewPhase
  // Only set while `phase` is `idle`.
  idleSecs?: number
}

// Severity the operator attaches to a preview's message.
export type PreviewMessageSeverity = 'failure' | 'degraded' | 'unknown'

export interface PreviewMessage {
  severity: PreviewMessageSeverity
  text: string
}

// One preview pod's recent output.
export interface PreviewPodLogs {
  cluster?: string
  pod: string
  container: string
  logs: string
}

// Why a preview is in the phase the session list reports.
export interface PreviewDetail {
  name: string
  image: string
  message?: PreviewMessage
  clusters?: Record<string, string>
  logs?: PreviewPodLogs[]
  logsError?: string
}

export interface OperatorSessionSummary {
  id: string
  key: string
  namespace: string
  owner: OperatorSessionOwner
  target: OperatorSessionTarget | null
  createdAt: string
  durationSecs?: number
  lockedPorts?: OperatorLockedPort[]
  queueSplits?: OperatorQueueSplits
  httpFilter?: OperatorSessionHttpFilter | null
  preview?: OperatorPreviewSession
}

// Reachability of the operator, as the sidebar consumes it.
export const OPERATOR_WATCH = {
  NotStarted: 'not_started',
  Watching: 'watching',
  Error: 'error',
  Unavailable: 'unavailable',
  KubernetesUnavailable: 'kubernetes_unavailable',
} as const

export type OperatorWatchStatus =
  | { status: typeof OPERATOR_WATCH.NotStarted }
  | { status: typeof OPERATOR_WATCH.Watching }
  | { status: typeof OPERATOR_WATCH.Error; message: string }
  | { status: typeof OPERATOR_WATCH.Unavailable; reason: string }
  | {
      status: typeof OPERATOR_WATCH.KubernetesUnavailable
      message: string
    }

// A session of the developer's organization, from the MetalBear Cloud sessions-manager
// (`/api/v2/cloud/sessions`). Serverless targets run without an operator, so this is the only
// place teammates' sessions on them show up.
export interface CloudSession {
  id: string
  environment: string
  service: string
  replicaId: string
  userSessionId: string
  owner?: { userId: string; email: string }
  createdAt: string
  connected: boolean
}

// `loggedOut` means the developer has no usable `mirrord login`, so they don't use MetalBear
// Cloud. `email` is set only once a login was read, so its absence includes failing to check.
export interface CloudSessionsResponse {
  status: 'available' | 'loggedOut' | 'unavailable'
  reason?: string
  email?: string
  sessions: CloudSession[]
}

export interface OperatorLicense {
  fingerprint: string | null
  organization: string
}

// v2 `GET /api/v2/operator/sessions?context&namespace`
export interface OperatorSessionsResponse {
  context: string | null
  status:
    | 'available'
    | 'notInstalled'
    | 'kubernetesUnavailable'
    | 'operatorUnavailable'
  reason?: string
  sessions: OperatorSessionSummary[]
  // Absent against operators that don't report preview environments separately.
  previewSessions?: OperatorPreviewSession[]
}

// Chaos rules ("mirrord chaos"), scoped to a local exec session (see mirrord-intproxy's
// `session_monitor::chaos::rules`). Only the Tcp selector and the Latency/ConnectionError effects
// are implemented server-side today — Http and Fs selectors exist in the Rust enum but are
// rejected with an "unimplemented" error, so we don't model them here yet.
export type ConnectionErrorType = 'reset' | 'timed_out' | 'refused'

export interface ChaosEffectLatency {
  read_ms?: number | undefined
  write_ms?: number | undefined
  jitter_ms?: number | undefined
}

export interface ChaosEffectConnectionError {
  error_type: ConnectionErrorType
}

export type ChaosEffect =
  | { latency: ChaosEffectLatency }
  | { connection_error: ChaosEffectConnectionError }

export type ChaosSelector =
  | { type: 'tcp'; upstream: string; percentage: number; effect: ChaosEffect }
  | { type: 'none' }

export interface ChaosRule {
  id: string
  name?: string | null
  priority: number
  selector: ChaosSelector
  hit_count: number
}

export type ChaosEffectRequest =
  | { latency: ChaosEffectLatency }
  | {
      connection_error: {
        type: ConnectionErrorType
      }
    }

export interface ChaosRuleRequest {
  name?: string | null | undefined
  priority?: number | null | undefined
  effect: ChaosEffectRequest
  selector: {
    upstream: string
    percentage?: number | null | undefined
  }
}

// Client-side view of a chaos rule. The server has no pause bit, so a paused rule
// is deleted server-side and kept here with its config and frozen hit count;
// re-arming recreates it (`serverId` changes, `key` stays stable for React).
export type ChaosEffectKind = 'latency' | ConnectionErrorType

export interface ClientChaosRule {
  key: string
  serverId: string | null
  name: string
  upstream: string
  effectKind: ChaosEffectKind
  readMs: number
  writeMs: number
  jitterMs: number
  percentage: number
  priority: number
  armed: boolean
  hits: number
  serverHits: number
  spark: SparkBucket[]
  flash: boolean
}

export interface SparkBucket {
  id: number
  value: number
}

export interface CapturedBody {
  text: string
  size: number
  truncated: boolean
}

export interface CapturedResponse {
  status: number
  headers: [string, string][]
  duration_ms: number
}

export interface ReplayRun {
  number: number
  at_ms: number
  response: CapturedResponse
  body: CapturedBody
}

// A newer session can send a reason that this list doesn't have yet.
export type NotReplayable =
  | 'upgraded'
  | 'body_too_large'
  | 'body_incomplete'
  | (string & {})

export interface CapturedRequestSummary {
  id: number
  captured_at_ms: number
  mode: string
  port: number
  method: string
  path: string
  status: number | null
  duration_ms: number | null
  body_size: number
  not_replayable: NotReplayable | null
  replay_count: number
}

export interface CapturedRequest extends CapturedRequestSummary {
  version: string
  headers: [string, string][]
  body: CapturedBody
  response: CapturedResponse | null
  replays: ReplayRun[]
}

/** A split-queue message that the operator kept for a session, so it can be published again. */
export interface KeptQueueMessage {
  id: number
  captured_at: string
  /** The `mirrord subscribe` event of the message: `queue_message` or `kafka_message`. */
  event: {
    queue_message?: { queue_name: string; message_id?: string }
    kafka_message?: { topic: string; partition: number; offset: number }
  }
  body_size: number
  body_preview: string
  not_replayable?: string
  replay_count: number
}

export interface ReplayedQueueMessage {
  id: number
  message_id?: string
  replay_count: number
}
