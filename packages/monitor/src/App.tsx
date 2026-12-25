import { useState, useEffect, useCallback, useMemo, useRef } from 'react'
import { CloudCog, CloudOff, KeyRound } from 'lucide-react'
import type {
  CloudSessionsResponse,
  OperatorSessionSummary,
  OperatorWatchStatus,
  SessionInfo,
} from './types'
import SessionSidebar from './components/SessionSidebar'
import SessionDetail from './components/SessionDetail'
import AppHeader from './components/AppHeader'
import EmptySessionState from './components/EmptySessionState'
import FunnelHero from './components/FunnelHero'
import ConnectOperatorModal from './components/ConnectOperatorModal'
import OperatorSessionDetail from './components/OperatorSessionDetail'
import type { ThemePref } from './theme'
import {
  initAnalytics,
  setTelemetryEnabled,
  setLicenseGroup,
  trackEvent,
  emitUserBlocked,
  emitUserSucceeded,
} from './analytics'
import { api, UnauthorizedError } from './api'
import { selectKubeContext, useKubeContexts } from './contextStore'
import { collectEvents } from './eventsStore'
import { useNamespaces } from './namespacesStore'
import { cancelReplayOfEndedSession } from './hooks/useReplay'
import { useTelemetryPref } from './hooks/useTelemetryPref'
import { strings } from './strings'
import {
  pingExtension,
  joinViaExtension,
  leaveViaExtension,
  type ExtensionState,
} from './extensionBridge'
import { usesCloud, withPreviewSessions } from './utils'

const LOCAL_POLL_INTERVAL = 2000
const OPERATOR_POLL_INTERVAL = 5000
const EXTENSION_POLL_INTERVAL = 4000

/**
 * Theme is owned by the `mirrord-ui` shell (so a single top-right toggle controls both tabs). The
 * monitor receives the resolved values and forwards them to its settings dialog and header logo.
 */
export interface MonitorProps {
  theme: ThemePref
  isDarkMode: boolean
  onThemeChange: (theme: ThemePref) => void
  // Whether the monitor tab is the one on screen. The monitor stays mounted while hidden, so
  // its top-bar controls only portal into the shell when it is actually active. Defaults to
  // true so a standalone mount still shows them.
  active?: boolean
}

export default function App({
  theme,
  isDarkMode,
  onThemeChange,
  active = true,
}: MonitorProps) {
  const [sessions, setSessions] = useState<SessionInfo[]>([])
  const [operatorSessions, setOperatorSessions] = useState<
    OperatorSessionSummary[]
  >([])
  const [cloud, setCloud] = useState<CloudSessionsResponse | null>(null)
  const [watchStatus, setWatchStatus] = useState<OperatorWatchStatus | null>(
    null,
  )
  const [selectedKind, setSelectedKind] = useState<'local' | 'operator' | null>(
    null,
  )
  const selectedKindRef = useRef(selectedKind)
  useEffect(() => {
    selectedKindRef.current = selectedKind
  }, [selectedKind])
  const [selectedId, setSelectedId] = useState<string | null>(null)
  const [connectModalOpen, setConnectModalOpen] = useState(false)
  const [extensionState, setExtensionState] = useState<ExtensionState>({
    installed: false,
    supportsBridge: false,
  })
  const [connected, setConnected] = useState(false)
  const [staleToken, setStaleToken] = useState(false)
  // A rejected token stays rejected, so report the block once instead of on every poll tick.
  const staleTokenReported = useRef(false)
  const [loading, setLoading] = useState(true)
  const [telemetryPref, setTelemetryPref] = useTelemetryPref()

  // Context/namespace selection. `selectedContext === null` means "follow the kubeconfig's current
  // context". The context is shared with the other tabs of this browser tab; the namespace is the
  // monitor's own. Neither is persisted, so two browser tabs view two clusters independently — the
  // server holds no shared "current context".
  const selection = useKubeContexts()
  const {
    contexts,
    current: currentContext,
    selected: selectedContext,
  } = selection
  // `null` = all namespaces. Applied server-side (the operator-sessions request carries it); local
  // sessions are never filtered by it.
  const [selectedNamespace, setSelectedNamespace] = useState<string | null>(
    null,
  )
  const effectiveContext = selectedContext ?? currentContext
  const {
    namespaces,
    loading: namespacesLoading,
    error: namespacesError,
  } = useNamespaces(effectiveContext)

  useEffect(() => {
    collectEvents(selection)
  }, [selection])

  const defaultNamespaceFor = useCallback(
    (context: string | null): string | null =>
      context
        ? (contexts.find((c) => c.name === context)?.namespace ?? null)
        : null,
    [contexts],
  )

  useEffect(() => {
    const params = new URLSearchParams(window.location.search)
    const token = params.get('token')
    if (token) {
      const url = new URL(window.location.href)
      url.searchParams.delete('token')
      window.history.replaceState({}, '', url.toString())
    }
  }, [])

  useEffect(() => {
    if (selectedKind && selectedId) return
    const firstLocal = sessions[0]
    if (firstLocal) {
      setSelectedKind('local')
      setSelectedId(firstLocal.session_id)
      return
    }
    const firstOperator = operatorSessions[0]
    if (firstOperator) {
      setSelectedKind('operator')
      setSelectedId(firstOperator.id)
    }
  }, [sessions, operatorSessions, selectedKind, selectedId])

  useEffect(() => {
    if (sessions.length === 0) return
    const sessionAllowsTelemetry = sessions.every(
      (s) => s.config?.['telemetry'] !== false,
    )
    const shouldCapture = sessionAllowsTelemetry && telemetryPref
    initAnalytics(shouldCapture)
    setTelemetryEnabled(shouldCapture)
  }, [sessions, telemetryPref])

  // Local sessions are host-global and change on user action; poll them (the "connected" indicator
  // reflects poll health). No WebSocket: every v2 resource is fetched over HTTP.
  useEffect(() => {
    let cancelled = false
    const poll = () => {
      api
        .listSessions()
        .then((data) => {
          if (cancelled) return
          setSessions(data)
          cancelReplayOfEndedSession(data)
          setConnected(true)
          setStaleToken(false)
          staleTokenReported.current = false
        })
        .catch((err: unknown) => {
          if (cancelled) return
          console.error(err)
          setConnected(false)
          const stale = err instanceof UnauthorizedError
          setStaleToken(stale)
          if (stale && !staleTokenReported.current) {
            staleTokenReported.current = true
            emitUserBlocked('ui_token_stale', { status: 401 })
          }
        })
        .finally(() => {
          if (!cancelled) setLoading(false)
        })
    }
    poll()
    const t = setInterval(poll, LOCAL_POLL_INTERVAL)
    return () => {
      cancelled = true
      clearInterval(t)
    }
  }, [])

  // Clear a stale local selection when its session disappears from the polled list.
  useEffect(() => {
    if (selectedKind !== 'local' || selectedId === null) return
    if (!sessions.some((s) => s.session_id === selectedId)) setSelectedId(null)
  }, [sessions, selectedId, selectedKind])

  // Follows the context, whichever tab changed it: the namespace filter defaults to the context's
  // configured namespace (shipped inline on each context) so the view matches a plain
  // `mirrord exec`, and a previous cluster's sessions are dropped so the poll refetches.
  const followedContext = useRef<string | null>()
  useEffect(() => {
    if (contexts.length === 0 || followedContext.current === effectiveContext)
      return
    const first = followedContext.current === undefined
    followedContext.current = effectiveContext
    setSelectedNamespace(defaultNamespaceFor(effectiveContext))
    if (first) return

    setOperatorSessions([])
    setSelectedId((prev) =>
      selectedKindRef.current === 'operator' ? null : prev,
    )
  }, [contexts, effectiveContext, defaultNamespaceFor])

  // The operator license identifies the licensed organization; fetch it once per context so ui
  // usage is attributed to that org in analytics, rather than on every session poll.
  useEffect(() => {
    let cancelled = false
    api
      .getOperatorLicense(effectiveContext)
      .then((license) => {
        if (cancelled || !license?.fingerprint) return
        setLicenseGroup(license.fingerprint, license.organization)
      })
      .catch(() => undefined)
    return () => {
      cancelled = true
    }
  }, [effectiveContext])

  // Not tied to the kube context: the sessions-manager lists the sessions of the organization
  // the developer's `mirrord login` names.
  useEffect(() => {
    let cancelled = false
    let timeout: ReturnType<typeof setTimeout> | undefined

    const poll = async () => {
      try {
        const resp = await api.listCloudSessions()
        if (!cancelled) setCloud(resp)
      } catch (err: unknown) {
        if (cancelled) return
        console.error(err)
        // Keep the login the last response read: the request failing doesn't change it.
        setCloud(
          (prev) =>
            prev && {
              ...prev,
              status: 'unavailable',
              reason: String(err),
              sessions: [],
            },
        )
      } finally {
        if (!cancelled) {
          timeout = setTimeout(() => void poll(), OPERATOR_POLL_INTERVAL)
        }
      }
    }

    void poll()
    return () => {
      cancelled = true
      if (timeout !== undefined) clearTimeout(timeout)
    }
  }, [])

  useEffect(() => {
    let cancelled = false
    let timeout: ReturnType<typeof setTimeout> | undefined

    const poll = async () => {
      try {
        const resp = await api.listOperatorSessions(
          effectiveContext,
          selectedNamespace,
        )
        if (cancelled) return

        setOperatorSessions(
          withPreviewSessions(resp.sessions, resp.previewSessions),
        )
        setWatchStatus(
          resp.status === 'available'
            ? { status: 'watching' }
            : resp.status === 'notInstalled'
              ? {
                  status: 'unavailable',
                  reason: resp.reason ?? 'operator not available',
                }
              : {
                  status:
                    resp.status === 'kubernetesUnavailable'
                      ? 'kubernetes_unavailable'
                      : 'error',
                  message:
                    resp.reason ??
                    (resp.status === 'kubernetesUnavailable'
                      ? 'Kubernetes access failed'
                      : 'Could not read the mirrord operator status'),
                },
        )
      } catch (err: unknown) {
        if (cancelled) return
        console.error(err)
        setWatchStatus({ status: 'error', message: String(err) })
      } finally {
        if (!cancelled) {
          timeout = setTimeout(() => void poll(), OPERATOR_POLL_INTERVAL)
        }
      }
    }

    void poll()
    return () => {
      cancelled = true
      if (timeout !== undefined) clearTimeout(timeout)
    }
  }, [effectiveContext, selectedNamespace])

  const refreshExtensionState = useCallback(async () => {
    const state = await pingExtension()
    setExtensionState(state)
  }, [])

  useEffect(() => {
    void refreshExtensionState()
    const t = setInterval(
      () => void refreshExtensionState(),
      EXTENSION_POLL_INTERVAL,
    )
    return () => clearInterval(t)
  }, [refreshExtensionState])

  const handleJoinViaExtension = useCallback(
    async (key: string, context: string | null) => {
      const result = await joinViaExtension(key, context)
      if (result.ok) {
        setExtensionState((prev) => ({
          ...prev,
          joinedKey: result.joinedKey ?? key,
        }))
        emitUserSucceeded('operator_session_joined', { key })
      } else {
        emitUserBlocked('operator_session_join_failed', {
          key,
          ...(result.error && { error: result.error }),
        })
      }
      return result
    },
    [],
  )

  const handleLeaveViaExtension = useCallback(async () => {
    const result = await leaveViaExtension()
    if (result.ok) {
      setExtensionState((prev) => ({ ...prev, joinedKey: null }))
    }
    return result
  }, [])

  const handleKill = useCallback(async (id: string) => {
    await api.killSession(id)
  }, [])

  const handleKillAll = useCallback(async () => {
    trackEvent('session_monitor_kill_all', { count: sessions.length })
    for (const s of sessions) {
      await api.killSession(s.session_id)
    }
  }, [sessions])

  const handleSelectLocal = useCallback((id: string) => {
    if (id === '') {
      setSelectedId(null)
      setSelectedKind(null)
      return
    }
    setSelectedId(id)
    setSelectedKind('local')
  }, [])

  const handleSelectOperator = useCallback((id: string) => {
    setSelectedId(id)
    setSelectedKind('operator')
  }, [])

  const localIds = useMemo(
    () => new Set(sessions.map((s) => s.session_id)),
    [sessions],
  )
  const [currentUserK8s, setCurrentUserK8s] = useState<string | null>(null)
  useEffect(() => {
    let cancelled = false
    api
      .currentUser(effectiveContext)
      .then(({ k8sUsername }) => {
        if (!cancelled) setCurrentUserK8s(k8sUsername)
      })
      .catch(() => undefined)
    return () => {
      cancelled = true
    }
  }, [effectiveContext])
  const yoursOperatorSessions = useMemo(
    () =>
      currentUserK8s
        ? operatorSessions.filter(
            (s) =>
              !localIds.has(s.id) && s.owner.k8sUsername === currentUserK8s,
          )
        : [],
    [operatorSessions, localIds, currentUserK8s],
  )
  const teamSessions = useMemo(
    () =>
      operatorSessions.filter(
        (s) =>
          !localIds.has(s.id) &&
          (!currentUserK8s || s.owner.k8sUsername !== currentUserK8s),
      ),
    [operatorSessions, localIds, currentUserK8s],
  )

  const selectedLocal = useMemo(
    () =>
      selectedKind === 'local'
        ? sessions.find((s) => s.session_id === selectedId)
        : undefined,
    [selectedKind, selectedId, sessions],
  )
  const selectedOperator = useMemo(
    () =>
      selectedKind === 'operator'
        ? operatorSessions.find((s) => s.id === selectedId)
        : undefined,
    [selectedKind, selectedId, operatorSessions],
  )

  const cloudUser = usesCloud(cloud)
  const showFunnelHero =
    !cloudUser &&
    !selectedLocal &&
    !selectedOperator &&
    watchStatus?.status === 'unavailable'
  // Only in place of the operator and Kubernetes guidance it replaces: with an operator to watch,
  // a Cloud user gets the same overview as anyone else.
  const showCloudOverview =
    cloudUser &&
    (watchStatus?.status === 'unavailable' ||
      watchStatus?.status === 'kubernetes_unavailable')

  const [searchQuery, setSearchQuery] = useState('')

  return (
    <div className="bg-background text-foreground flex h-full flex-col">
      <AppHeader
        active={active}
        connected={connected}
        isDarkMode={isDarkMode}
        theme={theme}
        onThemeChange={onThemeChange}
        telemetryEnabled={telemetryPref}
        onTelemetryChange={setTelemetryPref}
        currentUser={currentUserK8s}
        contexts={contexts}
        currentContext={currentContext}
        selectedContext={selectedContext}
        onSelectContext={selectKubeContext}
        namespaces={namespaces}
        selectedNamespace={selectedNamespace}
        onSelectNamespace={setSelectedNamespace}
        namespacesLoading={namespacesLoading}
        namespacesError={namespacesError}
      />
      <div className="flex flex-1 overflow-hidden">
        <SessionSidebar
          sessions={sessions}
          selectedId={selectedKind === 'local' ? selectedId : null}
          loading={loading}
          onSelect={handleSelectLocal}
          onKill={(id) => void handleKill(id)}
          onKillAll={() => void handleKillAll()}
          operatorSessions={teamSessions}
          yoursOperatorSessions={yoursOperatorSessions}
          allOperatorSessions={operatorSessions}
          watchStatus={watchStatus}
          cloud={cloud}
          selectedOperatorId={selectedKind === 'operator' ? selectedId : null}
          onSelectOperator={handleSelectOperator}
          onConnectOperator={() => setConnectModalOpen(true)}
          joinedKey={extensionState.joinedKey ?? null}
          query={searchQuery}
          onQueryChange={setSearchQuery}
        />
        <div className="flex-1 overflow-hidden">
          {staleToken ? (
            <div className="flex h-full items-center justify-center p-8">
              <div className="border-destructive/40 bg-destructive/5 flex max-w-xl gap-4 rounded-lg border p-5">
                <KeyRound className="text-destructive mt-0.5 h-6 w-6 shrink-0" />
                <div>
                  <h2 className="text-sm font-semibold">
                    {strings.staleToken.title}
                  </h2>
                  <p className="text-muted-foreground mt-1 text-sm leading-relaxed">
                    {strings.staleToken.help}
                  </p>
                </div>
              </div>
            </div>
          ) : selectedLocal ? (
            <SessionDetail
              session={selectedLocal}
              onKill={() => void handleKill(selectedLocal.session_id)}
              extensionState={extensionState}
              onJoin={() =>
                handleJoinViaExtension(
                  selectedLocal.key ?? '',
                  selectedLocal.context ?? null,
                )
              }
              onLeave={handleLeaveViaExtension}
            />
          ) : selectedOperator ? (
            <OperatorSessionDetail
              session={selectedOperator}
              extensionState={extensionState}
              onJoin={() =>
                handleJoinViaExtension(selectedOperator.key, effectiveContext)
              }
              onLeave={handleLeaveViaExtension}
              context={effectiveContext}
            />
          ) : showFunnelHero ? (
            <FunnelHero onConnect={() => setConnectModalOpen(true)} />
          ) : showCloudOverview ? (
            <div className="flex h-full items-center justify-center p-8">
              <div className="flex max-w-sm flex-col items-center gap-3 text-center">
                <CloudCog className="text-muted-foreground/40 h-7 w-7" />
                <h2 className="text-foreground text-base font-semibold">
                  {strings.cloudOverview.title}
                </h2>
                <p className="text-muted-foreground text-xs">
                  {strings.cloudOverview.body}
                </p>
              </div>
            </div>
          ) : watchStatus?.status === 'kubernetes_unavailable' ? (
            <div className="flex h-full items-center justify-center p-8">
              <div className="border-destructive/40 bg-destructive/5 flex max-w-xl gap-4 rounded-lg border p-5">
                <CloudOff className="text-destructive mt-0.5 h-6 w-6 shrink-0" />
                <div>
                  <h2 className="text-sm font-semibold">
                    {strings.kubernetesAccess.title}
                  </h2>
                  <p className="text-muted-foreground mt-1 text-sm leading-relaxed">
                    {strings.kubernetesAccess.help}
                  </p>
                  <pre className="bg-muted text-muted-foreground mt-3 max-h-32 overflow-auto whitespace-pre-wrap break-words rounded p-3 text-xs">
                    {watchStatus.message}
                  </pre>
                </div>
              </div>
            </div>
          ) : (
            <EmptySessionState />
          )}
        </div>
      </div>
      <ConnectOperatorModal
        open={connectModalOpen}
        onOpenChange={setConnectModalOpen}
        watchStatus={watchStatus}
      />
    </div>
  )
}
