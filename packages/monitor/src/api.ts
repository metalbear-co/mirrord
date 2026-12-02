import type {
  CapturedRequest,
  CapturedRequestSummary,
  ChaosRule,
  ChaosRuleRequest,
  CloudSessionsResponse,
  ContextsResponse,
  KeptQueueMessage,
  NamespacesResponse,
  OperatorLicense,
  OperatorSessionsResponse,
  PreviewDetail,
  ReplayRun,
  ReplayedQueueMessage,
  SessionInfo,
} from './types'
import { emitUserBlocked, emitUserSucceeded } from './analytics'

const HTTP_NOT_FOUND = 404

let authToken: string | null = null

if (typeof window !== 'undefined') {
  const urlToken = new URLSearchParams(window.location.search).get('token')
  if (urlToken) {
    authToken = urlToken
    sessionStorage.setItem('mirrord_ui_token', urlToken)
  } else {
    authToken = sessionStorage.getItem('mirrord_ui_token')
  }
}

function withToken(path: string): string {
  if (!authToken) return path
  const sep = path.includes('?') ? '&' : '?'
  return `${path}${sep}token=${encodeURIComponent(authToken)}`
}

// The context is a query param on every cluster-touching endpoint (null = kubeconfig current
// context), so each browser tab drives its own selection independently.
function contextParam(context: string | null): string {
  return context ? `?context=${encodeURIComponent(context)}` : ''
}

function chaosRulesPath(sessionId: string, ruleId?: string): string {
  const base = `/api/chaos/rules/${encodeURIComponent(sessionId)}`
  return ruleId ? `${base}/${encodeURIComponent(ruleId)}` : base
}

function replayPath(sessionId: string, requestId?: number): string {
  const base = `/api/replay/${encodeURIComponent(sessionId)}`
  return requestId === undefined ? base : `${base}/${requestId}`
}

async function chaosErrorMessage(r: Response): Promise<string> {
  const body = await r.text().catch(() => '')
  return body || `${r.status} ${r.statusText}`
}

export const api = {
  listSessions: async (): Promise<SessionInfo[]> => {
    const r = await fetch(withToken('/api/v2/local/sessions'), {
      credentials: 'include',
    })
    if (!r.ok) {
      throw new Error(`Failed to fetch sessions: ${r.status} ${r.statusText}`)
    }
    const data = (await r.json()) as SessionInfo[]
    return data
  },

  getSession: async (sessionId: string): Promise<SessionInfo | null> => {
    const r = await fetch(
      withToken(`/api/v2/local/sessions/${encodeURIComponent(sessionId)}`),
      {
        credentials: 'include',
      },
    )
    if (!r.ok) {
      if (r.status !== HTTP_NOT_FOUND) {
        emitUserBlocked('session_fetch_failed', {
          session_id: sessionId,
          status: r.status,
          error: r.statusText,
        })
      }
      return null
    }
    emitUserSucceeded('session_loaded', {
      session_id: sessionId,
    })
    const data = (await r.json()) as SessionInfo
    return data
  },

  killSession: async (sessionId: string): Promise<void> => {
    let r: Response
    try {
      r = await fetch(
        withToken(`/api/v2/local/sessions/${encodeURIComponent(sessionId)}`),
        {
          method: 'DELETE',
          credentials: 'include',
        },
      )
    } catch (err) {
      emitUserBlocked('session_kill_failed', {
        session_id: sessionId,
        error: err instanceof Error ? err.message : String(err),
      })
      return
    }
    if (!r.ok) {
      emitUserBlocked('session_kill_failed', {
        session_id: sessionId,
        status: r.status,
        error: r.statusText,
      })
    } else {
      emitUserSucceeded('session_killed', {
        session_id: sessionId,
      })
    }
  },

  eventStreamUrl: (sessionId: string): string =>
    withToken(`/api/v2/local/sessions/${encodeURIComponent(sessionId)}/events`),

  // `namespace` narrows the stream to one namespace, and `null` streams every namespace that the
  // kube user may see.
  operatorEventStreamUrl: (
    context: string | null,
    unmatched: boolean,
    namespace: string | null,
  ): string => {
    const params = new URLSearchParams()
    if (context) params.set('context', context)
    if (unmatched) params.set('unmatched', 'true')
    if (namespace) params.set('namespace', namespace)
    const query = params.toString()
    return withToken(`/api/v2/operator/events${query ? `?${query}` : ''}`)
  },

  /** Returns null for a session that doesn't keep requests. */
  listCapturedRequests: async (
    sessionId: string,
  ): Promise<CapturedRequestSummary[] | null> => {
    const r = await fetch(withToken(replayPath(sessionId)), {
      credentials: 'include',
    })
    if (!r.ok) {
      const body = await r.text().catch(() => '')
      // The session API of a mirrord version without replay answers with an empty 404.
      if (r.status === HTTP_NOT_FOUND && body === '') return null
      throw new Error(body || `${r.status} ${r.statusText}`)
    }
    return (await r.json()) as CapturedRequestSummary[]
  },

  getCapturedRequest: async (
    sessionId: string,
    requestId: number,
  ): Promise<CapturedRequest> => {
    const r = await fetch(withToken(replayPath(sessionId, requestId)), {
      credentials: 'include',
    })
    if (!r.ok) throw new Error(await chaosErrorMessage(r))
    return (await r.json()) as CapturedRequest
  },

  replayRequest: async (
    sessionId: string,
    requestId: number,
    signal: AbortSignal,
  ): Promise<ReplayRun> => {
    const r = await fetch(
      withToken(`${replayPath(sessionId, requestId)}/replay`),
      { method: 'POST', credentials: 'include', signal },
    )
    if (!r.ok) {
      emitUserBlocked('replay_request_failed', { session_id: sessionId })
      throw new Error(await chaosErrorMessage(r))
    }
    const run = (await r.json()) as ReplayRun
    emitUserSucceeded('replay_request_sent', {
      session_id: sessionId,
      status: run.response.status,
    })
    return run
  },

  listQueueMessages: async (sessionId: string): Promise<KeptQueueMessage[]> => {
    const r = await fetch(withToken(`${replayPath(sessionId)}/messages`), {
      credentials: 'include',
    })
    if (!r.ok) throw new Error(await chaosErrorMessage(r))
    return (await r.json()) as KeptQueueMessage[]
  },

  replayQueueMessage: async (
    sessionId: string,
    messageId: number,
  ): Promise<ReplayedQueueMessage> => {
    const r = await fetch(
      withToken(`${replayPath(sessionId)}/messages/${messageId}/replay`),
      { method: 'POST', credentials: 'include' },
    )
    if (!r.ok) {
      emitUserBlocked('replay_queue_message_failed', { session_id: sessionId })
      throw new Error(await chaosErrorMessage(r))
    }
    emitUserSucceeded('replay_queue_message_sent', { session_id: sessionId })
    return (await r.json()) as ReplayedQueueMessage
  },

  listChaosRules: async (sessionId: string): Promise<ChaosRule[]> => {
    const r = await fetch(withToken(chaosRulesPath(sessionId)), {
      credentials: 'include',
    })
    if (!r.ok) {
      if (r.status === HTTP_NOT_FOUND) return []
      throw new Error(await chaosErrorMessage(r))
    }
    return (await r.json()) as ChaosRule[]
  },

  createChaosRule: async (
    sessionId: string,
    rule: ChaosRuleRequest,
  ): Promise<ChaosRule> => {
    const r = await fetch(withToken(chaosRulesPath(sessionId)), {
      method: 'POST',
      credentials: 'include',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(rule),
    })
    if (!r.ok) {
      emitUserBlocked('chaos_rule_create_failed', {
        session_id: sessionId,
      })
      throw new Error(await chaosErrorMessage(r))
    }
    emitUserSucceeded('chaos_rule_created', {
      session_id: sessionId,
    })
    return (await r.json()) as ChaosRule
  },

  updateChaosRule: async (
    sessionId: string,
    ruleId: string,
    rule: ChaosRuleRequest,
  ): Promise<ChaosRule> => {
    const r = await fetch(withToken(chaosRulesPath(sessionId, ruleId)), {
      method: 'PUT',
      credentials: 'include',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(rule),
    })
    if (!r.ok) {
      emitUserBlocked('chaos_rule_update_failed', {
        session_id: sessionId,
        rule_id: ruleId,
      })
      throw new Error(await chaosErrorMessage(r))
    }
    emitUserSucceeded('chaos_rule_updated', {
      session_id: sessionId,
      rule_id: ruleId,
    })
    return (await r.json()) as ChaosRule
  },

  deleteChaosRule: async (sessionId: string, ruleId: string): Promise<void> => {
    const r = await fetch(withToken(chaosRulesPath(sessionId, ruleId)), {
      method: 'DELETE',
      credentials: 'include',
    })
    if (!r.ok) {
      emitUserBlocked('chaos_rule_delete_failed', {
        session_id: sessionId,
        rule_id: ruleId,
      })
      throw new Error(await chaosErrorMessage(r))
    }
    emitUserSucceeded('chaos_rule_deleted', {
      session_id: sessionId,
      rule_id: ruleId,
    })
  },

  // Cluster sessions for the selected context, filtered to the selected namespace (null = all).
  listOperatorSessions: async (
    context: string | null,
    namespace: string | null,
  ): Promise<OperatorSessionsResponse> => {
    const params = new URLSearchParams()
    if (context) params.set('context', context)
    if (namespace) params.set('namespace', namespace)
    const qs = params.toString()
    const path = qs
      ? `/api/v2/operator/sessions?${qs}`
      : '/api/v2/operator/sessions'
    const r = await fetch(withToken(path), { credentials: 'include' })
    if (!r.ok) {
      throw new Error(
        `Failed to fetch operator sessions: ${r.status} ${r.statusText}`,
      )
    }
    const data = (await r.json()) as OperatorSessionsResponse
    return data
  },

  listCloudSessions: async (): Promise<CloudSessionsResponse> => {
    const r = await fetch(withToken('/api/v2/cloud/sessions'), {
      credentials: 'include',
    })
    if (!r.ok) {
      throw new Error(
        `Failed to fetch cloud sessions: ${r.status} ${r.statusText}`,
      )
    }
    return (await r.json()) as CloudSessionsResponse
  },

  // Why one preview is in its current phase.
  getPreviewDetail: async (
    id: string,
    context: string | null,
    namespace: string | null,
    logs: boolean,
  ): Promise<PreviewDetail | null> => {
    const params = new URLSearchParams()
    if (context) params.set('context', context)
    if (namespace) params.set('namespace', namespace)
    if (logs) params.set('logs', 'true')
    const qs = params.toString()
    const base = `/api/v2/operator/previews/${encodeURIComponent(id)}`
    const r = await fetch(withToken(qs ? `${base}?${qs}` : base), {
      credentials: 'include',
    })
    // A preview the operator has already cleaned up is gone, not an error worth surfacing.
    if (r.status === HTTP_NOT_FOUND) return null
    if (!r.ok) {
      throw new Error(
        `Failed to fetch preview detail: ${r.status} ${r.statusText}`,
      )
    }
    return (await r.json()) as PreviewDetail
  },

  getOperatorLicense: async (
    context: string | null,
  ): Promise<OperatorLicense | null> => {
    const r = await fetch(
      withToken(`/api/v2/operator/license${contextParam(context)}`),
      {
        credentials: 'include',
      },
    )
    if (!r.ok) return null
    const data = (await r.json()) as OperatorLicense
    return data
  },

  listContexts: async (): Promise<ContextsResponse> => {
    const r = await fetch(withToken('/api/v2/kube/contexts'), {
      credentials: 'include',
    })
    if (!r.ok)
      throw new Error(`Failed to fetch contexts: ${r.status} ${r.statusText}`)
    const data = (await r.json()) as ContextsResponse
    return data
  },

  listNamespaces: async (
    context: string | null,
  ): Promise<NamespacesResponse> => {
    const r = await fetch(
      withToken(`/api/v2/kube/namespaces${contextParam(context)}`),
      {
        credentials: 'include',
      },
    )
    if (!r.ok)
      throw new Error(`Failed to fetch namespaces: ${r.status} ${r.statusText}`)
    const data = (await r.json()) as NamespacesResponse
    return data
  },

  currentUser: async (
    context: string | null,
  ): Promise<{ k8sUsername: string | null }> => {
    const r = await fetch(
      withToken(`/api/v2/kube/user${contextParam(context)}`),
      {
        credentials: 'include',
      },
    )
    if (!r.ok) {
      emitUserBlocked('me_fetch_failed', {
        status: r.status,
        error: r.statusText,
      })
      return { k8sUsername: null }
    }
    const data = (await r.json()) as { username?: string | null }
    emitUserSucceeded('me_loaded')
    return { k8sUsername: data.username ?? null }
  },
}
